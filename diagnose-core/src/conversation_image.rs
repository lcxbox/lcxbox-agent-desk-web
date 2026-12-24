//! Durable screenshot attachment contract. Pixels are stored outside session JSON.
use crate::{chat::ChatMessage, model_egress::ModelEgressPolicy, session::PersistedAgentSession};
use base64::Engine as _;
use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    data_lineage::ContentRef,
    visual_evidence::{VisualEvidenceFrame, VisualEvidenceStatus},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub frame: VisualEvidenceFrame,
    /// Exact source text and model authorization; image bytes live separately.
    pub message: ChatMessage,
}

pub fn error(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

impl ImageAttachment {
    /// Preserve the reviewed image/source binding in the shared quota store.
    pub fn attachment_record(
        &self,
        session: &PersistedAgentSession,
        pixels: &[u8],
    ) -> Result<crate::conversation_attachment::batch::PreparedAttachment, AgentError> {
        use crate::conversation_attachment::{
            AttachmentMetadata, AttachmentSource, Availability, ContentKind,
        };
        if self.frame.conversation_id != session.conversation_id
            || !self.matches_device_scope(&session.device_id)
            || (session.device_id.is_empty() && !session.admits_agent_device(&self.frame.device_id))
        {
            return Err(error("Screenshot belongs to another conversation"));
        }
        let metadata = AttachmentMetadata {
            attachment_id: self.frame.evidence_id.clone(),
            conversation_id: session.conversation_id.clone(),
            actor_id: session.actor_id.clone(),
            device_id: session.device_id.clone(),
            message_id: self.message.message_id.clone(),
            source: AttachmentSource::ToolResult {
                tool_call_id: self.frame.tool_call_id.clone(),
            },
            part: "image".into(),
            kind: ContentKind::Image,
            media_type: self
                .frame
                .media_type
                .clone()
                .ok_or_else(|| error("Screenshot media type is missing"))?,
            original_bytes: pixels.len() as u64,
            size_bytes: pixels.len() as u64,
            source_truncated: false,
            storage_truncated: false,
            created_at_unix_ms: self.frame.captured_at_unix_ms,
            last_accessed_at_unix_ms: self.frame.captured_at_unix_ms,
            availability: Availability::Available,
            image_source: Some(self.clone()),
            source_envelope: None,
        };
        metadata.verify(pixels)?;
        Ok(crate::conversation_attachment::batch::PreparedAttachment {
            metadata,
            content: pixels.to_vec(),
        })
    }

    pub(crate) fn matches_device_scope(&self, device_id: &str) -> bool {
        if !device_id.is_empty() {
            return self.frame.device_id == device_id;
        }
        self.message.data_envelope.as_ref().and_then(|envelope| {
            crate::visual_evidence::selected_image_device(envelope, &self.frame.tool_call_id)
        }) == Some(self.frame.device_id.as_str())
    }

    pub fn prepare(
        session: &PersistedAgentSession,
        frame: &VisualEvidenceFrame,
        policy: Option<&ModelEgressPolicy>,
    ) -> Result<(Self, Vec<u8>), AgentError> {
        let message = session
            .conversation
            .iter()
            .rev()
            .find(|m| m.tool_call_id.as_deref() == Some(frame.tool_call_id.as_str()))
            .ok_or_else(|| error("Screenshot result is missing"))?
            .clone();
        let mut message = if let Some(policy) = policy {
            let request = crate::seam::ModelRequest::text_only(
                vec![message],
                crate::prompt::ResponseFormatSpec::None,
            );
            let authorized = policy
                .authorize_request_with_history(request, &session.conversation)
                .map_err(|e| e.agent_error())?;
            let envelope = authorized
                .input_envelopes
                .into_iter()
                .next()
                .ok_or_else(|| error("Screenshot is not authorized for the current model"))?;
            let mut message = authorized
                .request
                .messages
                .into_iter()
                .next()
                .ok_or_else(|| error("Screenshot is not authorized for the current model"))?;
            message.set_label(Some(envelope));
            message
        } else {
            message
        };
        let url = message
            .image_data_urls
            .drain(..)
            .next()
            .ok_or_else(|| error("Screenshot pixels are missing"))?;
        let info =
            crate::image_input::validate_image_data_url(&url).map_err(|e| error(e.to_string()))?;
        let pixels = base64::engine::general_purpose::STANDARD
            .decode(url.split_once(',').unwrap().1)
            .map_err(|_| error("Invalid screenshot encoding"))?;
        let digest = format!("{:x}", Sha256::digest(&pixels));
        let mut frame = frame.clone();
        frame.preview_data_url = None;
        frame.status = VisualEvidenceStatus::Available;
        frame.expires_at_unix_ms = None;
        frame.digest_sha256 = Some(digest.clone());
        frame.content = Some(ContentRef::Artifact {
            artifact_id: frame.evidence_id.clone(),
            sha256: digest,
            size_bytes: pixels.len() as u64,
            media_type: info.media_type,
        });
        Ok((Self { frame, message }, pixels))
    }

    pub fn restore(&self, pixels: &[u8]) -> Result<ChatMessage, AgentError> {
        let Some(ContentRef::Artifact {
            artifact_id,
            sha256,
            size_bytes,
            media_type,
        }) = &self.frame.content
        else {
            return Err(error("Screenshot attachment metadata is invalid"));
        };
        if self.frame.media_type.as_deref() != Some(media_type.as_str())
            || self.frame.size_bytes != *size_bytes
            || self.frame.digest_sha256.as_deref() != Some(sha256.as_str())
            || self.message.tool_call_id.as_deref() != Some(self.frame.tool_call_id.as_str())
            || artifact_id != &self.frame.evidence_id
            || *size_bytes != pixels.len() as u64
            || *sha256 != format!("{:x}", Sha256::digest(pixels))
        {
            return Err(error("Screenshot attachment integrity check failed"));
        }
        let mut message = self.message.clone();
        message.set_image(Some(
            crate::conversation_attachment::upload::format_image_data_url(media_type, pixels),
        ));
        let bytes =
            crate::model_egress::message_content_bytes(&message).map_err(|e| e.agent_error())?;
        let envelope = message
            .data_envelope
            .as_ref()
            .ok_or_else(|| error("Screenshot authorization is missing"))?;
        envelope
            .validate()
            .map_err(|_| error("Screenshot authorization is invalid"))?;
        let declared_size = envelope.content.size_bytes();
        if declared_size != bytes.len() as u64 {
            return Err(error("Screenshot authorization does not match its content"));
        }
        Ok(message)
    }
}

#[cfg(test)]
pub fn authorize_read(
    message: &ChatMessage,
    policy: Option<&ModelEgressPolicy>,
) -> Result<(), AgentError> {
    authorize_read_observed(
        message,
        policy,
        &crate::model_observability::tool::ToolObservation::default(),
    )
}

pub fn authorize_read_observed(
    message: &ChatMessage,
    policy: Option<&ModelEgressPolicy>,
    observation: &crate::model_observability::tool::ToolObservation,
) -> Result<(), AgentError> {
    use crate::model_observability::{InputIssue, PermissionOutcome, Stage};
    let policy = policy.ok_or_else(|| error("Current model authorization is unavailable"))?;
    let envelope = message.data_envelope.as_ref().ok_or_else(|| {
        observation.reject(Stage::Reference, InputIssue::ReferenceUnavailable);
        error("Screenshot authorization is missing")
    })?;
    let invalid_label = envelope.validate().is_err();
    if invalid_label || !policy.has_gateway_authority(envelope) {
        if invalid_label {
            observation.reject(Stage::Reference, InputIssue::ReferenceUnavailable);
        } else {
            observation.permission(PermissionOutcome::PolicyRejected);
        }
        return Err(error(
            "Stored screenshot is not authorized for the current model. Ask the owner for fresh authorized evidence.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (PersistedAgentSession, ImageAttachment, Vec<u8>) {
        fixture_with_body("screen captured")
    }

    fn fixture_with_body(body: &str) -> (PersistedAgentSession, ImageAttachment, Vec<u8>) {
        use crate::{
            chat::ChatMessage, image_input::validate_image_data_url, session::AgentSessionSurface,
        };
        use desk_agent_protocol::{AgentScope, data_lineage::*};
        let scope = AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        };
        let mut session =
            PersistedAgentSession::new("conversation", "owner", "device", 1, scope.clone(), "now");
        session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session.begin_focus_epoch(1, vec![]).unwrap();
        session
            .begin_turn("turn", Some("request".into()), None, 1, scope, "now")
            .unwrap();
        let url = "data:image/png;base64,AQID";
        let mut message = ChatMessage::tool_result("result", "call", body).with_image(url);
        let payload = crate::model_egress::message_content_bytes(&message).unwrap();
        message.data_envelope = Some(DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "envelope".into(),
            content: ContentRef::EphemeralObservation {
                observation_id: "observation".into(),
                size_bytes: payload.len() as u64,
                expires_at_unix_ms: 600_000,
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
                expires_at_unix_ms: Some(600_000),
                delete_with_run: true,
            },
        });
        session.conversation.push(message);
        let frame = crate::visual_evidence::record_live_observation(
            &mut session,
            "call",
            url,
            &validate_image_data_url(url).unwrap(),
            300_000,
        )
        .unwrap();
        let (attachment, pixels) = ImageAttachment::prepare(&session, &frame, None).unwrap();
        (session, attachment, pixels)
    }

    #[test]
    fn pixels_survive_history_projection_without_becoming_fresh_authority() {
        let (mut session, attachment, pixels) = fixture();
        session.visual_evidence = vec![attachment.frame.clone()];
        let original = attachment.restore(&pixels).unwrap();
        let encoded = session.encode_json_for_storage().unwrap();
        assert!(!encoded.contains("base64,AQID"));
        assert!(encoded.contains(&attachment.frame.evidence_id));
        let recovered = PersistedAgentSession::decode_json(&encoded).unwrap();
        let frames =
            crate::visual_evidence::durable_projection(&recovered.visual_evidence, 9_999_999);
        assert_eq!(frames[0].status, VisualEvidenceStatus::Available);
        assert!(frames[0].preview_data_url.is_none());
        assert_eq!(attachment.restore(&pixels).unwrap(), original);
        assert_eq!(
            original.data_envelope.unwrap().retention.expires_at_unix_ms,
            Some(600_000)
        );
    }
    #[test]
    fn restored_window_image_uses_original_alias_without_refreshing_the_observation() {
        let window = serde_json::json!({
            "token":"opaque-window", "snapshot_id":"desktop", "object_kind":"window",
            "expires_at":"2030-01-01T00:00:00Z"
        });
        let body = serde_json::json!({"ReadContext":{"ScreenCaptureCurrent":{
            "window":window, "width":320, "height":200
        }}})
        .to_string();
        let (mut session, attachment, pixels) = fixture_with_body(&body);
        session.ui_references.register(&window, "result").unwrap();
        let part = attachment.attachment_record(&session, &pixels).unwrap();
        let metadata: crate::conversation_attachment::AttachmentMetadata =
            serde_json::from_slice(&serde_json::to_vec(&part.metadata).unwrap()).unwrap();
        metadata.verify(&part.content).unwrap();
        let restored = metadata.image_source.unwrap().restore(&pixels).unwrap();
        let session =
            PersistedAgentSession::decode_json(&session.encode_json_for_storage().unwrap())
                .unwrap();
        for id in ["result", "attachment-read", "another-read"] {
            let mut view = restored.clone();
            view.message_id = id.into();
            crate::ui_model_ids::project_result_view(&mut view, Some(&session.ui_references), None);
            let value: serde_json::Value = serde_json::from_str(&view.text).unwrap();
            let frame = &value["ReadContext"]["ScreenCaptureCurrent"];
            assert_eq!(frame["window"]["id"], "w1");
            assert_eq!(frame["width"], 320);
            assert!(!view.text.contains("opaque-window"));
            assert_eq!(view.image_data_urls, restored.image_data_urls);
            assert_eq!(view.data_envelope, restored.data_envelope);
        }
        assert_eq!(restored.text, body);
        assert!(
            !session
                .ui_references
                .observation_alias("w1", "attachment-read", "w")
        );
    }

    #[test]
    fn tampered_pixels_and_source_metadata_are_rejected() {
        let (_, mut attachment, pixels) = fixture();
        assert!(attachment.restore(&[3, 2, 1]).is_err());
        attachment.message.text.push_str("forged");
        assert!(attachment.restore(&pixels).is_err());
    }
    #[test]
    fn unified_record_preserves_image_authority_and_rejects_rebinding() {
        let (session, image, pixels) = fixture();
        let mut part = image.attachment_record(&session, &pixels).unwrap();
        assert_eq!(part.metadata.size_bytes, pixels.len() as u64);
        assert_eq!(part.metadata.created_at_unix_ms, 300_000);
        assert_eq!(part.metadata.last_accessed_at_unix_ms, 300_000);
        assert_eq!(image.frame.captured_at_unix_ms, 300_000);
        let encoded = serde_json::to_string(&part.metadata).unwrap();
        assert!(!encoded.contains("data:image"));
        let restored: crate::conversation_attachment::AttachmentMetadata =
            serde_json::from_str(&encoded).unwrap();
        restored.verify(&part.content).unwrap();
        assert_eq!(
            restored.image_source.unwrap().restore(&pixels).unwrap(),
            image.restore(&pixels).unwrap()
        );
        part.metadata.message_id = "different-result".into();
        assert!(part.metadata.verify(&part.content).is_err());
        let mut other = session.clone();
        other.conversation_id = "another-conversation".into();
        assert!(image.attachment_record(&other, &pixels).is_err());
    }
    #[test]
    fn stored_images_follow_the_gateway_family_but_never_leave_it() {
        let (_, attachment, pixels) = fixture();
        let message = attachment.restore(&pixels).unwrap();
        let mut policy = ModelEgressPolicy {
            destination: message.data_envelope.as_ref().unwrap().allowed_destinations[0].clone(),
            selected_source_tools: Default::default(),
            export_authorization_id: "current".into(),
            now_unix_ms: 9_999_999,
            byte_cap: 1024 * 1024,
            permission_resume: false,
        };
        authorize_read(&message, Some(&policy)).unwrap();
        if let desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            model_id,
            profile_revision,
            ..
        } = &mut policy.destination
        {
            *model_id = "other-vision-model".into();
            *profile_revision += 1;
        }
        authorize_read(&message, Some(&policy)).unwrap();
        policy
            .authorize_request(crate::seam::ModelRequest::text_only(
                vec![message.clone()],
                crate::prompt::ResponseFormatSpec::None,
            ))
            .unwrap();
        // A new endpoint or credential of the family keeps the image.
        if let desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_revision,
            ..
        } = &mut policy.destination
        {
            *connection_revision += 1;
        }
        authorize_read(&message, Some(&policy)).unwrap();
        // Another gateway family never reads it.
        policy.destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "another".into(),
            connection_revision: 1,
            model_id: "visual".into(),
            profile_revision: 1,
        };
        assert!(authorize_read(&message, Some(&policy)).is_err());
        assert!(authorize_read(&message, None).is_err());
    }

    #[test]
    fn prepared_screenshot_preserves_exported_gateway_authority() {
        use crate::{
            chat::ChatMessage, image_input::validate_image_data_url, session::AgentSessionSurface,
        };
        use desk_agent_protocol::{AgentScope, data_lineage::*};
        let scope = AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        };
        let mut session =
            PersistedAgentSession::new("conversation", "owner", "device", 1, scope.clone(), "now");
        session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session.begin_focus_epoch(1, vec![]).unwrap();
        session
            .begin_turn("turn", Some("request".into()), None, 1, scope, "now")
            .unwrap();
        let url = "data:image/png;base64,AQID";
        let mut message =
            ChatMessage::tool_result("result", "call", "screen captured").with_image(url);
        let payload = crate::model_egress::message_content_bytes(&message).unwrap();
        message.data_envelope = Some(DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "tool-result-raw".into(),
            content: ContentRef::EphemeralObservation {
                observation_id: "observation".into(),
                size_bytes: payload.len() as u64,
                expires_at_unix_ms: 600_000,
            },
            provenance: DataProvenance {
                source_provider_id: "screen.current".into(),
                source_tool_name: crate::tool_names::READ_CURRENT_SCREEN.into(),
                source_object_id: None,
                source_envelope_ids: vec![],
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: vec![],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        });
        session.conversation.push(message);
        let frame = crate::visual_evidence::record_live_observation(
            &mut session,
            "call",
            url,
            &validate_image_data_url(url).unwrap(),
            300_000,
        )
        .unwrap();
        let policy = ModelEgressPolicy {
            destination: DestinationIdentity::Model {
                connection_id: "model-gateway".into(),
                connection_revision: 1,
                model_id: "visual".into(),
                profile_revision: 1,
            },
            selected_source_tools: [crate::tool_names::READ_CURRENT_SCREEN.to_owned()]
                .into_iter()
                .collect(),
            export_authorization_id: "export-1".into(),
            now_unix_ms: 300_000,
            byte_cap: 1024 * 1024,
            permission_resume: false,
        };
        let (attachment, pixels) =
            ImageAttachment::prepare(&session, &frame, Some(&policy)).unwrap();
        let restored = attachment.restore(&pixels).unwrap();
        authorize_read(&restored, Some(&policy)).unwrap();

        let same_gateway_other_model = ModelEgressPolicy {
            destination: DestinationIdentity::Model {
                connection_id: "model-gateway".into(),
                connection_revision: 2,
                model_id: "other-vision-model".into(),
                profile_revision: 2,
            },
            ..policy.clone()
        };
        authorize_read(&restored, Some(&same_gateway_other_model)).unwrap();

        let other_gateway = ModelEgressPolicy {
            destination: DestinationIdentity::Model {
                connection_id: "other-gateway".into(),
                connection_revision: 1,
                model_id: "visual".into(),
                profile_revision: 1,
            },
            ..policy
        };
        assert!(authorize_read(&restored, Some(&other_gateway)).is_err());
    }
}
