//! Provider-neutral validation and budgets for model image inputs.
//!
//! Images use a separate decoded-byte budget from text evidence. Callers validate
//! before persistence and again at the provider seam; the encoded-length check
//! runs before decoding so an oversized base64 string cannot force an oversized
//! allocation.

use base64::Engine as _;
use desk_agent_protocol::remote_tool::RemoteToolImage;

use crate::chat::ChatMessage;

pub const MAX_IMAGE_DECODED_BYTES: usize = 400_000;
pub const MAX_IMAGES_PER_REQUEST: usize = 4;
pub const MAX_REQUEST_IMAGE_DECODED_BYTES: usize = MAX_IMAGE_DECODED_BYTES * MAX_IMAGES_PER_REQUEST;

pub const ALLOWED_IMAGE_MEDIA_TYPES: [&str; 3] = ["image/jpeg", "image/png", "image/webp"];
pub const IMAGE_NOT_RETAINED_PLACEHOLDER: &str = "[image omitted from model history; use read_conversation_attachment with the screenshot attachment_id to retrieve stored pixels if available]";

/// Parse persisted tool JSON while accepting only our exact trailing image
/// placeholder. Arbitrary trailing text remains invalid.
pub fn structured_tool_result(text: &str) -> Result<serde_json::Value, serde_json::Error> {
    let text = text.trim_end();
    let text = text
        .strip_suffix(IMAGE_NOT_RETAINED_PLACEHOLDER)
        .unwrap_or(text)
        .trim_end();
    serde_json::from_str(text)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageDataUrlInfo {
    pub media_type: String,
    pub decoded_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageInputError {
    InvalidDataUrl,
    UnsupportedMediaType,
    InvalidBase64,
    EmptyImage,
    ImageTooLarge,
    TooManyImages,
    RequestTooLarge,
    MetadataMismatch,
    InvalidDimensions,
}

impl std::fmt::Display for ImageInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidDataUrl => "invalid image data URL",
            Self::UnsupportedMediaType => "unsupported image media type",
            Self::InvalidBase64 => "invalid image base64 payload",
            Self::EmptyImage => "image payload is empty",
            Self::ImageTooLarge => "image exceeds the decoded-byte limit",
            Self::TooManyImages => "request contains too many images",
            Self::RequestTooLarge => "request images exceed the decoded-byte limit",
            Self::MetadataMismatch => "image metadata does not match its data URL",
            Self::InvalidDimensions => "image dimensions must be non-zero",
        };
        f.write_str(message)
    }
}

impl std::error::Error for ImageInputError {}

fn max_encoded_len(max_decoded_bytes: usize) -> usize {
    max_decoded_bytes.div_ceil(3).saturating_mul(4)
}

/// Validate one canonical `data:image/...;base64,...` URL and return its trusted
/// media type and decoded size.
pub fn validate_image_data_url(url: &str) -> Result<ImageDataUrlInfo, ImageInputError> {
    let (header, payload) = url.split_once(',').ok_or(ImageInputError::InvalidDataUrl)?;
    let media_type = header
        .strip_prefix("data:")
        .and_then(|value| value.strip_suffix(";base64"))
        .ok_or(ImageInputError::InvalidDataUrl)?;
    if !ALLOWED_IMAGE_MEDIA_TYPES.contains(&media_type) {
        return Err(ImageInputError::UnsupportedMediaType);
    }
    if payload.is_empty() {
        return Err(ImageInputError::EmptyImage);
    }
    if payload.len() > max_encoded_len(MAX_IMAGE_DECODED_BYTES) {
        return Err(ImageInputError::ImageTooLarge);
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .map_err(|_| ImageInputError::InvalidBase64)?;
    if decoded.is_empty() {
        return Err(ImageInputError::EmptyImage);
    }
    if decoded.len() > MAX_IMAGE_DECODED_BYTES {
        return Err(ImageInputError::ImageTooLarge);
    }
    Ok(ImageDataUrlInfo {
        media_type: media_type.to_string(),
        decoded_bytes: decoded.len(),
    })
}

/// Validate request-level count and total decoded bytes.
pub fn validate_image_request<'a>(
    urls: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<ImageDataUrlInfo>, ImageInputError> {
    let mut infos = Vec::new();
    let mut total = 0usize;
    for url in urls {
        if infos.len() == MAX_IMAGES_PER_REQUEST {
            return Err(ImageInputError::TooManyImages);
        }
        let info = validate_image_data_url(url)?;
        total = total
            .checked_add(info.decoded_bytes)
            .ok_or(ImageInputError::RequestTooLarge)?;
        if total > MAX_REQUEST_IMAGE_DECODED_BYTES {
            return Err(ImageInputError::RequestTooLarge);
        }
        infos.push(info);
    }
    Ok(infos)
}

/// Validate the redundant metadata carried on the remote-tool wire.
pub fn validate_remote_tool_image(image: &RemoteToolImage) -> Result<(), ImageInputError> {
    if image.width == 0 || image.height == 0 {
        return Err(ImageInputError::InvalidDimensions);
    }
    let info = validate_image_data_url(&image.data_url)?;
    if info.media_type != image.media_type || info.decoded_bytes != image.decoded_bytes {
        return Err(ImageInputError::MetadataMismatch);
    }
    Ok(())
}

/// Validate an owner-UI-only document preview independently from model visual
/// input. The descriptor must not retain the raw worker page bytes.
pub fn validate_document_preview_frame(
    preview: &desk_agent_protocol::document_conversion::DocumentPreviewFrame,
) -> Result<(), ImageInputError> {
    if preview.descriptor.first_page.is_some()
        || preview.descriptor.preview_id != preview.page.preview_id
        || preview.page.page == 0
        || preview.page.page > preview.page.page_count
        || preview.page.page_count != preview.descriptor.page_count
        || preview.page.width == 0
        || preview.page.height == 0
    {
        return Err(ImageInputError::MetadataMismatch);
    }
    let info = validate_image_data_url(&preview.preview_data_url)?;
    if info.media_type != "image/png" {
        return Err(ImageInputError::UnsupportedMediaType);
    }
    Ok(())
}

pub fn validate_document_preview_page_frame(
    preview: &desk_agent_protocol::document_conversion::DocumentPreviewPageFrame,
) -> Result<(), ImageInputError> {
    if preview.page.preview_id.trim().is_empty()
        || preview.page.page == 0
        || preview.page.page > preview.page.page_count
        || preview.page.width == 0
        || preview.page.height == 0
    {
        return Err(ImageInputError::MetadataMismatch);
    }
    let info = validate_image_data_url(&preview.preview_data_url)?;
    if info.media_type != "image/png" {
        return Err(ImageInputError::UnsupportedMediaType);
    }
    Ok(())
}

/// Deterministic history projection of an original image receipt. Recovery does
/// not redistribute pixels or claim that a model observed them. Callers must
/// validate the original native receipt before using this text.
pub fn recovered_result_text(
    content: &str,
    image: Option<&str>,
) -> Result<String, ImageInputError> {
    let Some(url) = image else {
        return Ok(content.to_owned());
    };
    let info = validate_image_data_url(url)?;
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(url.as_bytes()));
    Ok(format!(
        "{content}\n[Original image receipt recovered; pixels are not retained in this conversation. Media type: {}; decoded bytes: {}; data URL SHA-256: {digest}.]",
        info.media_type, info.decoded_bytes
    ))
}

pub(crate) fn remove_image(message: &mut ChatMessage) {
    use desk_agent_protocol::data_lineage::{ContentRef, MAX_LINEAGE_ID_BYTES};
    if message.image_data_url.is_none() {
        return;
    }
    // Derive only from a receipt whose original payload is still verifiable.
    // An invalid receipt loses its label, so model egress fails closed.
    let source = message
        .data_envelope
        .as_ref()
        .filter(|source| {
            let size = source.content.size_bytes();
            source.validate().is_ok()
                && crate::model_egress::message_content_bytes(message)
                    .is_ok_and(|bytes| bytes.len() as u64 == size)
        })
        .cloned();
    message.set_image(None);
    let mut text = message.text.clone();
    if !text.contains(IMAGE_NOT_RETAINED_PLACEHOLDER) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(IMAGE_NOT_RETAINED_PLACEHOLDER);
    }
    message.replace_content_for_image_strip(text, None);
    if let Some(mut envelope) = source {
        let Ok(bytes) = crate::model_egress::message_content_bytes(message) else {
            return;
        };
        let source_id = envelope.envelope_id.clone();
        // Several messages can carry one screenshot label (the capture and each
        // later read of its attachment); the message id keeps their history
        // labels distinct within a request.
        envelope.envelope_id = format!("image-history-{}", message.message_id);
        if envelope.envelope_id.len() > MAX_LINEAGE_ID_BYTES {
            return;
        }
        // Keep a content-level expiry as well as the envelope retention bound.
        envelope.retention.expires_at_unix_ms = match envelope.content {
            ContentRef::EphemeralObservation {
                expires_at_unix_ms, ..
            } => Some(
                envelope
                    .retention
                    .expires_at_unix_ms
                    .map_or(expires_at_unix_ms, |old| old.min(expires_at_unix_ms)),
            ),
            _ => envelope.retention.expires_at_unix_ms,
        };
        envelope.content = ContentRef::Projection {
            projection: "image-history".into(),
            size_bytes: bytes.len() as u64,
            media_type: "text/plain;charset=utf-8".into(),
        };
        if !envelope.provenance.source_envelope_ids.contains(&source_id) {
            envelope.provenance.source_envelope_ids.push(source_id);
        }
        message.set_label(Some(envelope));
    }
}

/// Validate the newest image and replace every older image with a bounded text
/// placeholder. Agent sessions therefore carry at most one data URL, and only
/// while the current turn is active. An invalid newest image is an invariant
/// violation: return an error without silently dropping it; the loop's terminal
/// cleanup strips every image before persisting the failed turn.
pub fn retain_latest_session_image(messages: &mut [ChatMessage]) -> Result<(), ImageInputError> {
    let latest = messages
        .iter()
        .rposition(|message| message.image_data_url.is_some());
    if let Some(index) = latest {
        validate_image_data_url(
            messages[index]
                .image_data_url
                .as_deref()
                .unwrap_or_default(),
        )?;
        for (message_index, message) in messages.iter_mut().enumerate() {
            if message_index != index {
                remove_image(message);
            }
        }
    }
    Ok(())
}

/// Remove all image data before a turn reaches a persistent settled state. The
/// message remains as safe text metadata so history and restored tabs agree about
/// what happened without redistributing the original image.
pub fn strip_session_images(messages: &mut [ChatMessage]) {
    for message in messages {
        remove_image(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_url(bytes: &[u8]) -> String {
        format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        )
    }

    #[test]
    fn persisted_tool_json_accepts_only_the_known_image_suffix() {
        let raw = r#"{"window_geometry":{"width_millipoints":935000}}"#;
        let stored = format!("{raw}\n{IMAGE_NOT_RETAINED_PLACEHOLDER}");
        assert_eq!(
            structured_tool_result(raw).unwrap(),
            structured_tool_result(&stored).unwrap()
        );
        assert!(structured_tool_result(&format!("{raw}\nuntrusted suffix")).is_err());
        assert!(
            structured_tool_result(&format!("{{invalid}}\n{IMAGE_NOT_RETAINED_PLACEHOLDER}"))
                .is_err()
        );
    }

    #[test]
    fn image_history_rebinds_only_verified_receipts_without_expanding_authority() {
        use desk_agent_protocol::data_lineage::*;
        use sha2::{Digest, Sha256};
        let mut message = ChatMessage::tool_result("shot", "call", "capture metadata")
            .with_image(data_url(&[1, 2, 3]));
        let bytes = crate::model_egress::message_content_bytes(&message).unwrap();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        message.data_envelope = Some(DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "original-image".into(),
            content: ContentRef::ImmutableBlob {
                blob_id: "pixels".into(),
                sha256: digest.clone(),
                size_bytes: bytes.len() as u64,
                media_type: "application/octet-stream".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "screen.current".into(),
                source_tool_name: "read_current_screen".into(),
                source_object_id: None,
                source_envelope_ids: vec![],
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: vec![DestinationIdentity::Model {
                connection_id: "model".into(),
                connection_revision: 1,
                model_id: "visual".into(),
                profile_revision: 1,
            }],
            retention: RetentionBoundary {
                expires_at_unix_ms: Some(123456),
                delete_with_run: true,
            },
        });
        let original = message.data_envelope.clone().unwrap();
        // A message id too long to prefix loses its label instead of failing egress later.
        let mut oversized = message.clone();
        oversized.message_id = "s".repeat(250);
        strip_session_images(std::slice::from_mut(&mut oversized));
        assert_eq!(oversized.data_envelope, None);
        let mut tampered = message.clone();
        tampered.text.push_str("tampered");
        strip_session_images(std::slice::from_mut(&mut tampered));
        // An unverifiable receipt loses its label instead of keeping it on changed text.
        assert_eq!(tampered.data_envelope, None);
        strip_session_images(std::slice::from_mut(&mut message));
        let projected = message.data_envelope.as_ref().unwrap();
        assert_eq!(
            projected.envelope_id,
            format!("image-history-{}", message.message_id)
        );
        assert_eq!(
            projected.allowed_destinations,
            original.allowed_destinations
        );
        assert_eq!(projected.sensitivity, original.sensitivity);
        assert_eq!(projected.retention, original.retention);
        assert!(
            projected
                .provenance
                .source_envelope_ids
                .contains(&original.envelope_id)
        );
        let bytes = crate::model_egress::message_content_bytes(&message).unwrap();
        assert_eq!(projected.content_sha256(), None);
        assert!(
            matches!(&projected.content, ContentRef::Projection { projection, size_bytes, .. }
                if projection == "image-history" && *size_bytes == bytes.len() as u64)
        );
        projected.validate().unwrap();
        crate::sink_authorizer::authorize_model_history(
            &projected.allowed_destinations[0],
            &[crate::sink_authorizer::SinkInput {
                envelope: projected,
                bytes: &bytes,
            }],
            1,
            crate::sink_authorizer::MAX_SINK_BYTES,
        )
        .unwrap();
        let once = message.clone();
        strip_session_images(std::slice::from_mut(&mut message));
        assert_eq!(message, once);
    }

    #[test]
    fn repeated_reads_of_one_screenshot_keep_distinct_history_labels() {
        use desk_agent_protocol::data_lineage::*;
        let destination = DestinationIdentity::Model {
            connection_id: "model".into(),
            connection_revision: 1,
            model_id: "visual".into(),
            profile_revision: 1,
        };
        let shot = |message_id: &str, call: &str| {
            let mut message = ChatMessage::tool_result(message_id, call, "capture metadata")
                .with_image(data_url(&[1, 2, 3]));
            let bytes = crate::model_egress::message_content_bytes(&message).unwrap();
            // The capture and each restored attachment read carry the same label.
            message.data_envelope = Some(DataEnvelope {
                schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
                envelope_id: "screen-label".into(),
                content: ContentRef::EphemeralObservation {
                    observation_id: "pixels".into(),
                    size_bytes: bytes.len() as u64,
                    expires_at_unix_ms: 123456,
                },
                provenance: DataProvenance {
                    source_provider_id: "screen.current".into(),
                    source_tool_name: "read_current_screen".into(),
                    source_object_id: None,
                    source_envelope_ids: vec![],
                },
                sensitivity: Sensitivity::Sensitive,
                allowed_destinations: vec![destination.clone()],
                retention: RetentionBoundary {
                    expires_at_unix_ms: None,
                    delete_with_run: true,
                },
            });
            message
        };
        let mut messages = vec![
            shot("capture", "capture-call"),
            shot("read-1", "read-call-1"),
            shot("read-2", "read-call-2"),
        ];
        retain_latest_session_image(&mut messages).unwrap();
        let older = &messages[..2];
        let labels = older
            .iter()
            .map(|message| message.data_envelope.clone().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(labels[0].envelope_id, "image-history-capture");
        assert_eq!(labels[1].envelope_id, "image-history-read-1");
        assert!(labels.iter().all(|label| {
            label.provenance.source_envelope_ids == vec!["screen-label".to_string()]
        }));
        let bytes = older
            .iter()
            .map(|message| crate::model_egress::message_content_bytes(message).unwrap())
            .collect::<Vec<_>>();
        crate::sink_authorizer::authorize_model_history(
            &destination,
            &[
                crate::sink_authorizer::SinkInput {
                    envelope: &labels[0],
                    bytes: &bytes[0],
                },
                crate::sink_authorizer::SinkInput {
                    envelope: &labels[1],
                    bytes: &bytes[1],
                },
            ],
            2,
            crate::sink_authorizer::MAX_SINK_BYTES,
        )
        .unwrap();
    }

    #[test]
    fn valid_data_url_reports_decoded_size() {
        let info = validate_image_data_url(&data_url(&[1, 2, 3])).unwrap();
        assert_eq!(info.media_type, "image/jpeg");
        assert_eq!(info.decoded_bytes, 3);
    }

    #[test]
    fn rejects_bad_shape_mime_base64_and_empty_payload() {
        assert_eq!(
            validate_image_data_url("https://example.test/a.jpg").unwrap_err(),
            ImageInputError::InvalidDataUrl
        );
        assert_eq!(
            validate_image_data_url("data:image/gif;base64,AAAA").unwrap_err(),
            ImageInputError::UnsupportedMediaType
        );
        assert_eq!(
            validate_image_data_url("data:image/jpeg;base64,***").unwrap_err(),
            ImageInputError::InvalidBase64
        );
        assert_eq!(
            validate_image_data_url("data:image/jpeg;base64,").unwrap_err(),
            ImageInputError::EmptyImage
        );
    }

    #[test]
    fn rejects_oversized_payload_before_decode() {
        let url = format!(
            "data:image/jpeg;base64,{}",
            "A".repeat(max_encoded_len(MAX_IMAGE_DECODED_BYTES) + 1)
        );
        assert_eq!(
            validate_image_data_url(&url).unwrap_err(),
            ImageInputError::ImageTooLarge
        );
    }

    #[test]
    fn request_budget_rejects_fifth_image() {
        let url = data_url(&[1]);
        assert_eq!(
            validate_image_request(std::iter::repeat_n(url.as_str(), 5)).unwrap_err(),
            ImageInputError::TooManyImages
        );
    }

    #[test]
    fn decoded_image_and_request_boundaries_are_exact() {
        let maximum = data_url(&vec![7; MAX_IMAGE_DECODED_BYTES]);
        assert_eq!(
            validate_image_data_url(&maximum).unwrap().decoded_bytes,
            MAX_IMAGE_DECODED_BYTES
        );
        let infos = validate_image_request(std::iter::repeat_n(maximum.as_str(), 4)).unwrap();
        assert_eq!(
            infos.iter().map(|info| info.decoded_bytes).sum::<usize>(),
            MAX_REQUEST_IMAGE_DECODED_BYTES
        );

        let oversized = data_url(&vec![7; MAX_IMAGE_DECODED_BYTES + 1]);
        assert_eq!(
            validate_image_data_url(&oversized).unwrap_err(),
            ImageInputError::ImageTooLarge
        );
    }

    #[test]
    fn session_retains_only_latest_image_then_strips_it() {
        let mut messages = vec![
            ChatMessage::text("one", crate::chat::ChatRole::Tool, "first")
                .with_image(data_url(&[1])),
            ChatMessage::text("two", crate::chat::ChatRole::Tool, "second")
                .with_image(data_url(&[2])),
        ];
        retain_latest_session_image(&mut messages).unwrap();
        assert!(messages[0].image_data_url.is_none());
        assert!(messages[0].text.contains(IMAGE_NOT_RETAINED_PLACEHOLDER));
        assert!(messages[1].image_data_url.is_some());

        strip_session_images(&mut messages);
        assert!(
            messages
                .iter()
                .all(|message| message.image_data_url.is_none())
        );
        assert!(messages[1].text.contains(IMAGE_NOT_RETAINED_PLACEHOLDER));
    }

    #[test]
    fn invalid_latest_session_image_fails_closed_without_partial_mutation() {
        let mut messages = vec![
            ChatMessage::text("one", crate::chat::ChatRole::Tool, "first")
                .with_image(data_url(&[1])),
            ChatMessage::text("two", crate::chat::ChatRole::Tool, "second")
                .with_image("data:image/jpeg;base64,***"),
        ];

        assert!(retain_latest_session_image(&mut messages).is_err());
        assert!(
            messages
                .iter()
                .all(|message| message.image_data_url.is_some()),
            "validation failure must not masquerade as successful compaction"
        );

        strip_session_images(&mut messages);
        assert!(
            messages
                .iter()
                .all(|message| message.image_data_url.is_none())
        );
    }

    #[test]
    fn remote_metadata_must_match_data_url() {
        let image = RemoteToolImage {
            data_url: data_url(&[1, 2, 3]),
            media_type: "image/jpeg".into(),
            width: 10,
            height: 20,
            decoded_bytes: 4,
        };
        assert_eq!(
            validate_remote_tool_image(&image).unwrap_err(),
            ImageInputError::MetadataMismatch
        );
    }
}
