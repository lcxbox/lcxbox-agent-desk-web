//! Public attachment metadata excludes source envelopes and internal references.
use desk_diagnose_core::conversation_attachment::{
    AttachmentMetadata, AttachmentSource, Availability, ContentKind,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Deserialize, ToSchema)]
pub struct AttachmentQuery {
    pub session: String,
    pub attachment: Option<String>,
    pub before: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteAttachments {
    pub session: String,
    pub attachment_ids: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AttachmentDto {
    pub attachment_id: String,
    pub message_id: String,
    pub origin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    pub part: String,
    pub kind: String,
    pub media_type: String,
    pub original_bytes: u64,
    pub stored_bytes: u64,
    pub source_truncated: bool,
    pub storage_truncated: bool,
    pub created_at_unix_ms: u64,
    pub last_accessed_at_unix_ms: u64,
    pub status: String,
    pub unavailable_at_unix_ms: Option<u64>,
}

impl From<AttachmentMetadata> for AttachmentDto {
    fn from(value: AttachmentMetadata) -> Self {
        let (status, unavailable_at_unix_ms) = match value.availability {
            Availability::Available => ("available", None),
            Availability::Deleted { at_unix_ms } => ("deleted", Some(at_unix_ms)),
            Availability::Evicted { at_unix_ms } => ("evicted", Some(at_unix_ms)),
        };
        let (origin, tool_call_id, file_name) = match value.source {
            AttachmentSource::ToolResult { tool_call_id } => {
                ("tool_result", Some(tool_call_id), None)
            }
            AttachmentSource::OwnerUpload { file_name } => ("owner_upload", None, Some(file_name)),
        };
        Self {
            attachment_id: value.attachment_id,
            message_id: value.message_id,
            origin: origin.into(),
            tool_call_id,
            file_name,
            part: value.part,
            kind: match value.kind {
                ContentKind::Json => "json",
                ContentKind::Text => "text",
                ContentKind::Image => "image",
            }
            .into(),
            media_type: value.media_type,
            original_bytes: value.original_bytes,
            stored_bytes: value.size_bytes,
            source_truncated: value.source_truncated,
            storage_truncated: value.storage_truncated,
            created_at_unix_ms: value.created_at_unix_ms,
            last_accessed_at_unix_ms: value.last_accessed_at_unix_ms,
            status: status.into(),
            unavailable_at_unix_ms,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AttachmentListDto {
    pub attachments: Vec<AttachmentDto>,
    pub cursor: Option<String>,
    pub used_bytes: u64,
    pub capacity_bytes: u64,
}

/// Format a hardened `Content-Disposition` header for owner attachment download.
/// Owner uploads keep their sanitized filename (with RFC 5987 UTF-8 encoding),
/// while tool results preserve the legacy synthetic extension name.
pub fn attachment_content_disposition(metadata: &AttachmentMetadata) -> String {
    match &metadata.source {
        AttachmentSource::OwnerUpload { file_name } => {
            let safe_name =
                desk_diagnose_core::conversation_attachment::upload::sanitize_file_name(file_name);
            let ascii_fallback: String = safe_name
                .chars()
                .map(|c| {
                    if c.is_ascii_graphic() && !matches!(c, '"' | '\\' | ';') {
                        c
                    } else if c == ' ' {
                        ' '
                    } else {
                        '_'
                    }
                })
                .collect();
            let ascii_fallback = if ascii_fallback.trim().is_empty() {
                "upload.txt".to_string()
            } else {
                ascii_fallback
            };
            let encoded = percent_encode_rfc5987(&safe_name);
            format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
        }
        AttachmentSource::ToolResult { .. } => {
            let extension = match metadata.kind {
                ContentKind::Json => "json",
                ContentKind::Text => "txt",
                ContentKind::Image => "image",
            };
            format!("attachment; filename=attachment.{extension}")
        }
    }
}

fn percent_encode_rfc5987(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        let is_attr_char = matches!(
            *byte,
            b'a'..=b'z'
                | b'A'..=b'Z'
                | b'0'..=b'9'
                | b'!'
                | b'#'
                | b'$'
                | b'&'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        );
        if is_attr_char {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

/// Binary download only; failures use the standard JSON business-error body.
#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct AttachmentBytes(pub Vec<u8>);

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadAttachment {
    pub session: String,
    pub attachment_id: String,
    pub cursor: Option<String>,
    pub queries: Option<Vec<String>>,
    #[serde(default)]
    pub ignore_case: bool,
    #[serde(default)]
    pub before_context: usize,
    #[serde(default)]
    pub after_context: usize,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

impl ReadAttachment {
    pub fn request(&self) -> desk_diagnose_core::conversation_attachment::read::ReadRequest {
        use desk_diagnose_core::conversation_attachment::read::{ReadMode, ReadRequest};
        ReadRequest {
            attachment_id: self.attachment_id.clone(),
            selection: match &self.queries {
                Some(queries) => ReadMode::Search {
                    queries: queries.clone(),
                    ignore_case: self.ignore_case,
                    before_context: self.before_context,
                    after_context: self.after_context,
                },
                None => ReadMode::Read {
                    start_line: self.start_line,
                    end_line: self.end_line,
                },
            },
            cursor: self.cursor.clone(),
            limit: 1000,
            max_bytes: desk_diagnose_core::conversation_attachment::MAX_PAGE_BYTES,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AttachmentLineDto {
    pub line: usize,
    pub byte_offset_in_line: usize,
    pub text: String,
    pub matched_queries: Vec<usize>,
    pub context: bool,
    pub line_complete: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AttachmentPageDto {
    pub attachment_id: String,
    pub queries: Vec<String>,
    pub lines: Vec<AttachmentLineDto>,
    pub body_bytes: usize,
    pub has_more: bool,
    pub cursor: Option<String>,
    pub storage_truncated: bool,
    pub json_fragment: bool,
}

/// Owner views number every line, so a line-range block is split into rows.
impl From<desk_diagnose_core::conversation_attachment::read::ReadPage> for AttachmentPageDto {
    fn from(page: desk_diagnose_core::conversation_attachment::read::ReadPage) -> Self {
        let mut lines = Vec::new();
        if let Some(content) = page.content {
            let mut offset = content.byte_offset_in_line;
            for (index, text) in content.text.split_inclusive('\n').enumerate() {
                lines.push(AttachmentLineDto {
                    line: content.start_line + index,
                    byte_offset_in_line: offset,
                    // Only the last line of a file lacks a terminator, so an
                    // unterminated row ends the page early only when more follows.
                    line_complete: text.ends_with('\n') || !page.has_more,
                    text: text.into(),
                    matched_queries: Vec::new(),
                    context: false,
                });
                offset = 0;
            }
        }
        lines.extend(page.lines.into_iter().map(|line| AttachmentLineDto {
            line: line.line,
            byte_offset_in_line: line.byte_offset_in_line,
            text: line.text,
            matched_queries: line.matched_queries,
            context: line.context,
            line_complete: line.line_complete,
        }));
        Self {
            attachment_id: page.attachment_id,
            queries: page.queries,
            lines,
            body_bytes: page.body_bytes,
            has_more: page.has_more,
            cursor: page.cursor,
            storage_truncated: page.storage_truncated,
            json_fragment: page.json_fragment,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_diagnose_core::conversation_attachment::read::{ReadMode, ReadRequest, read_page};

    fn text_metadata(content: &str) -> AttachmentMetadata {
        AttachmentMetadata {
            attachment_id: "a".into(),
            conversation_id: "conversation".into(),
            actor_id: "owner".into(),
            device_id: "device".into(),
            message_id: "message".into(),
            source: AttachmentSource::ToolResult {
                tool_call_id: "call".into(),
            },
            part: "body".into(),
            kind: ContentKind::Text,
            media_type: "text/plain".into(),
            original_bytes: content.len() as u64,
            size_bytes: content.len() as u64,
            source_truncated: false,
            storage_truncated: false,
            created_at_unix_ms: 1,
            last_accessed_at_unix_ms: 1,
            availability: Availability::Available,
            image_source: None,
            source_envelope: None,
        }
    }

    fn page(content: &str, max_bytes: usize, cursor: Option<String>) -> AttachmentPageDto {
        let request = ReadRequest {
            attachment_id: "a".into(),
            selection: ReadMode::Read {
                start_line: Some(2),
                end_line: None,
            },
            limit: 1000,
            max_bytes,
            cursor,
        };
        read_page(&text_metadata(content), content.as_bytes(), &request)
            .unwrap()
            .into()
    }

    fn rows(page: &AttachmentPageDto) -> Vec<(usize, usize, &str, bool)> {
        page.lines
            .iter()
            .map(|line| {
                let row = (
                    line.line,
                    line.byte_offset_in_line,
                    line.text.as_str(),
                    line.line_complete,
                );
                assert!(line.matched_queries.is_empty() && !line.context);
                row
            })
            .collect()
    }

    #[test]
    fn owner_pages_number_each_line_of_a_line_range_block() {
        let content = "zero\none\r\ntwo-long-line-x\nend";
        let first = page(content, 13, None);
        assert_eq!(
            rows(&first),
            vec![(2, 0, "one\r\n", true), (3, 0, "two-long", false)]
        );
        assert!(first.has_more);
        let second = page(content, 13, first.cursor.clone());
        assert_eq!(
            rows(&second),
            vec![(3, 8, "-line-x\n", true), (4, 0, "end", true)]
        );
        assert!(!second.has_more);
    }

    #[test]
    fn attachment_dto_projects_tool_result_and_owner_upload_origins() {
        let tool = AttachmentDto::from(text_metadata("line\n"));
        assert_eq!(tool.origin, "tool_result");
        assert_eq!(tool.tool_call_id.as_deref(), Some("call"));
        assert_eq!(tool.file_name, None);
        let tool_json = serde_json::to_value(&tool).unwrap();
        assert!(tool_json.get("file_name").is_none());
        assert_eq!(tool_json["tool_call_id"], "call");

        let mut upload_meta = text_metadata("line\n");
        upload_meta.source = AttachmentSource::OwnerUpload {
            file_name: "app.log".into(),
        };
        upload_meta.part = "upload".into();
        let upload = AttachmentDto::from(upload_meta);
        assert_eq!(upload.origin, "owner_upload");
        assert_eq!(upload.tool_call_id, None);
        assert_eq!(upload.file_name.as_deref(), Some("app.log"));
        let upload_json = serde_json::to_value(&upload).unwrap();
        assert!(upload_json.get("tool_call_id").is_none());
        assert_eq!(upload_json["file_name"], "app.log");
        assert_eq!(
            attachment_content_disposition(&text_metadata("line\n")),
            "attachment; filename=attachment.txt"
        );
        let mut utf8_upload = text_metadata("line\n");
        utf8_upload.source = AttachmentSource::OwnerUpload {
            file_name: "错误日志 final.log".into(),
        };
        utf8_upload.part = "upload".into();
        let disposition = attachment_content_disposition(&utf8_upload);
        assert!(disposition.contains("filename=\"____ final.log\""));
        assert!(
            disposition
                .contains("filename*=UTF-8''%E9%94%99%E8%AF%AF%E6%97%A5%E5%BF%97%20final.log")
        );
    }
}
