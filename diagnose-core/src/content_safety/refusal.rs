//! Stable, non-model-generated refusal reason keys.

use desk_agent_protocol::content_safety::{ContentSafetyDecision, StreamRetractionReason};

/// Stable key selected by server policy and localized by the control end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReasonKey {
    Blocked,
    SafeRedirect,
}

impl RefusalReasonKey {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "content_safety.blocked",
            Self::SafeRedirect => "content_safety.safe_redirect",
        }
    }
}

/// Return a fixed reason key for policy decisions. `Allow` has no refusal.
pub const fn refusal_reason_for(decision: ContentSafetyDecision) -> Option<RefusalReasonKey> {
    match decision {
        ContentSafetyDecision::Allow => None,
        ContentSafetyDecision::Block => Some(RefusalReasonKey::Blocked),
        ContentSafetyDecision::SafeRedirect => Some(RefusalReasonKey::SafeRedirect),
    }
}

/// Machine-readable stream reason for a policy refusal. `Allow` does not terminate
/// a stream and therefore has no retraction reason.
pub const fn stream_retraction_reason_for(
    decision: ContentSafetyDecision,
) -> Option<StreamRetractionReason> {
    match decision {
        ContentSafetyDecision::Allow => None,
        ContentSafetyDecision::Block => Some(StreamRetractionReason::PolicyBlocked),
        ContentSafetyDecision::SafeRedirect => Some(StreamRetractionReason::SafeRedirect),
    }
}

/// Fixed agent history placeholder. It records only the policy outcome and
/// never contains rejected model text, categories, rationale, or provider data.
pub const fn refusal_placeholder_for(decision: ContentSafetyDecision) -> Option<&'static str> {
    match decision {
        ContentSafetyDecision::Allow => None,
        ContentSafetyDecision::Block => {
            Some("The agent declined this turn under the content safety policy.")
        }
        ContentSafetyDecision::SafeRedirect => {
            Some("The agent declined this turn and provided a safety-oriented redirect.")
        }
    }
}

pub const SAFETY_RETRACTION_SOURCE_PROVIDER_ID: &str = "ai-agent-runtime";
pub const SAFETY_RETRACTION_SOURCE_TOOL_NAME: &str = "safety_retraction_placeholder";

/// Fixed placeholder text for a retracted message. It never contains rejected
/// content, categories, rationale, or provider error details.
pub fn retraction_placeholder_text(kind: crate::chat::SafetyRetractionKind) -> &'static str {
    use crate::chat::SafetyRetractionKind;
    match kind {
        SafetyRetractionKind::PolicyBlocked => {
            refusal_placeholder_for(ContentSafetyDecision::Block).unwrap()
        }
        SafetyRetractionKind::SafeRedirect => {
            refusal_placeholder_for(ContentSafetyDecision::SafeRedirect).unwrap()
        }
        SafetyRetractionKind::SafetyUnavailable => {
            "This message was withheld because content safety review was unavailable."
        }
    }
}

/// Deterministic public envelope derived solely from `(message_id, text)`.
/// `allowed_destinations` stays empty on persisted messages so the placeholder
/// remains portable across model destinations after egress validation.
pub fn build_retraction_placeholder_envelope(
    message_id: &str,
    text: &str,
) -> desk_agent_protocol::data_lineage::DataEnvelope {
    use desk_agent_protocol::data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance, RetentionBoundary,
        Sensitivity,
    };
    let sha256 = crate::model_egress::hex_digest(text.as_bytes());
    let message_digest = crate::model_egress::short_digest(message_id.as_bytes());
    DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: format!("safety-retracted-{message_digest}-{sha256}"),
        content: ContentRef::ImmutableBlob {
            blob_id: format!("safety-retracted-content-{}", &sha256[..32]),
            sha256,
            size_bytes: text.len() as u64,
            media_type: "text/plain;charset=utf-8".into(),
        },
        provenance: DataProvenance {
            source_provider_id: SAFETY_RETRACTION_SOURCE_PROVIDER_ID.into(),
            source_tool_name: SAFETY_RETRACTION_SOURCE_TOOL_NAME.into(),
            source_object_id: Some(message_id.to_string()),
            source_envelope_ids: Vec::new(),
        },
        sensitivity: Sensitivity::Public,
        allowed_destinations: Vec::new(),
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: false,
        },
    }
}

/// Construct a deterministic retracted placeholder message for `User` or `Assistant`.
pub fn build_retracted_placeholder_message(
    message_id: String,
    role: crate::chat::ChatRole,
    kind: crate::chat::SafetyRetractionKind,
) -> crate::chat::ChatMessage {
    debug_assert!(matches!(
        role,
        crate::chat::ChatRole::User | crate::chat::ChatRole::Assistant
    ));
    let text = retraction_placeholder_text(kind);
    let envelope = build_retraction_placeholder_envelope(&message_id, text);
    let mut message = crate::chat::ChatMessage::text(message_id, role, text);
    message.set_label(Some(envelope));
    message.safety_review_status = Some(crate::chat::MessageSafetyReviewStatus::Retracted(kind));
    message
}

/// Clear all payload fields in place while preserving message identity, replacing
/// the message with its fixed retraction placeholder and deterministic envelope.
pub fn retract_message_in_place(
    message: &mut crate::chat::ChatMessage,
    kind: crate::chat::SafetyRetractionKind,
) {
    debug_assert!(matches!(
        message.role,
        crate::chat::ChatRole::User | crate::chat::ChatRole::Assistant
    ));
    let text = retraction_placeholder_text(kind);
    let envelope = build_retraction_placeholder_envelope(&message.message_id, text);
    message.replace_content(text.to_owned(), Some(envelope));
    message.display = None;
    message.sample = None;
    message.reasoning = None;
    message.image_data_urls.clear();
    message.tool_calls.clear();
    message.tool_call_id = None;
    message.tool_ok = None;
    message.tool_status = None;
    message.authorization = None;
    message.background_task_id = None;
    message.sent_model_output = None;
    message.replay_disposition = None;
    message.stored_roots.clear();
    message.model_controls = None;
    message.normalized_inputs.clear();
    message.attachment_read = None;
    message.raw_result = None;
    message.pending_delivery_format = None;
    message.ui_retirements.clear();
    message.review_feedback = None;
    message.skill_bodies.clear();
    message.prepared_skills = None;
    message.content_sources = Default::default();
    message.public_instructions = false;
    message.denial_notices.clear();
    message.resolved_result = None;
    message.runtime_context = None;
    message.prepared_context_cost = Default::default();
    message.safety_review_status = Some(crate::chat::MessageSafetyReviewStatus::Retracted(kind));
}

/// Strictly verify a retraction placeholder envelope's closed metadata and hashes.
pub fn is_safety_retraction_placeholder_envelope(
    envelope: &desk_agent_protocol::data_lineage::DataEnvelope,
) -> bool {
    use desk_agent_protocol::data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DestinationIdentity, Sensitivity,
    };
    if envelope.validate().is_err()
        || envelope.schema_version != DATA_ENVELOPE_SCHEMA_VERSION
        || envelope.provenance.source_provider_id != SAFETY_RETRACTION_SOURCE_PROVIDER_ID
        || envelope.provenance.source_tool_name != SAFETY_RETRACTION_SOURCE_TOOL_NAME
        || !envelope.provenance.source_envelope_ids.is_empty()
        || envelope.sensitivity != Sensitivity::Public
        || envelope.retention.expires_at_unix_ms.is_some()
        || envelope.retention.delete_with_run
        || !(envelope.allowed_destinations.is_empty()
            || (envelope.allowed_destinations.len() == 1
                && matches!(
                    envelope.allowed_destinations[0],
                    DestinationIdentity::Model { .. }
                )))
    {
        return false;
    }
    let Some(message_id) = envelope.provenance.source_object_id.as_deref() else {
        return false;
    };
    let ContentRef::ImmutableBlob {
        blob_id,
        sha256,
        size_bytes,
        media_type,
    } = &envelope.content
    else {
        return false;
    };
    let matches_known_placeholder = [
        crate::chat::SafetyRetractionKind::PolicyBlocked,
        crate::chat::SafetyRetractionKind::SafeRedirect,
        crate::chat::SafetyRetractionKind::SafetyUnavailable,
    ]
    .into_iter()
    .any(|kind| {
        let text = retraction_placeholder_text(kind);
        *size_bytes == text.len() as u64
            && *sha256 == crate::model_egress::hex_digest(text.as_bytes())
    });
    let message_digest = crate::model_egress::short_digest(message_id.as_bytes());
    matches_known_placeholder
        && media_type == "text/plain;charset=utf-8"
        && *blob_id == format!("safety-retracted-content-{}", &sha256[..32])
        && envelope.envelope_id == format!("safety-retracted-{message_digest}-{sha256}")
}

/// Strictly verify that a message matches its server-owned retraction placeholder.
pub fn is_safety_retraction_placeholder_message(message: &crate::chat::ChatMessage) -> bool {
    if !matches!(
        message.role,
        crate::chat::ChatRole::User | crate::chat::ChatRole::Assistant
    ) {
        return false;
    }
    let Some(crate::chat::MessageSafetyReviewStatus::Retracted(kind)) =
        message.safety_review_status
    else {
        return false;
    };
    if message.text != retraction_placeholder_text(kind)
        || !message.tool_calls.is_empty()
        || !message.image_data_urls.is_empty()
        || message.reasoning.is_some()
        || message.replay_disposition.is_some()
        || !message.stored_roots.is_empty()
        || !message.normalized_inputs.is_empty()
        || message.model_controls.is_some()
        || message.attachment_read.is_some()
        || message.raw_result.is_some()
        || message.review_feedback.is_some()
    {
        return false;
    }
    let expected = build_retraction_placeholder_envelope(&message.message_id, &message.text);
    expected.validate().is_ok() && message.data_envelope.as_ref() == Some(&expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_stable_and_allow_has_no_refusal() {
        assert_eq!(
            refusal_reason_for(ContentSafetyDecision::Block)
                .unwrap()
                .as_str(),
            "content_safety.blocked"
        );
        assert_eq!(
            refusal_reason_for(ContentSafetyDecision::SafeRedirect)
                .unwrap()
                .as_str(),
            "content_safety.safe_redirect"
        );
        assert!(refusal_reason_for(ContentSafetyDecision::Allow).is_none());
        assert_eq!(
            stream_retraction_reason_for(ContentSafetyDecision::SafeRedirect),
            Some(StreamRetractionReason::SafeRedirect)
        );
        assert!(stream_retraction_reason_for(ContentSafetyDecision::Allow).is_none());
    }

    #[test]
    fn placeholder_envelope_accepts_only_known_text_and_empty_or_single_model_destination() {
        use desk_agent_protocol::data_lineage::{ContentRef, DestinationIdentity};
        let model_dest = DestinationIdentity::Model {
            connection_id: "gw:1".into(),
            connection_revision: 1,
            model_id: "m".into(),
            profile_revision: 1,
        };
        let mut env = build_retraction_placeholder_envelope(
            "msg-1",
            retraction_placeholder_text(crate::chat::SafetyRetractionKind::PolicyBlocked),
        );
        assert!(is_safety_retraction_placeholder_envelope(&env));

        env.allowed_destinations.push(model_dest.clone());
        assert!(is_safety_retraction_placeholder_envelope(&env));

        // Second destination is rejected.
        env.allowed_destinations.push(model_dest);
        assert!(!is_safety_retraction_placeholder_envelope(&env));

        // Non-model single destination is rejected.
        let mut non_model = build_retraction_placeholder_envelope(
            "msg-1",
            retraction_placeholder_text(crate::chat::SafetyRetractionKind::PolicyBlocked),
        );
        non_model
            .allowed_destinations
            .push(DestinationIdentity::LocalArtifact {
                workspace_id: "ws-1".into(),
            });
        assert!(!is_safety_retraction_placeholder_envelope(&non_model));

        // Arbitrary text digest is rejected even with matching envelope_id and blob_id.
        let forged = build_retraction_placeholder_envelope("msg-1", "forged text");
        assert!(!is_safety_retraction_placeholder_envelope(&forged));

        // Uppercase SHA-256 hex is rejected.
        let mut uppercase = build_retraction_placeholder_envelope(
            "msg-1",
            retraction_placeholder_text(crate::chat::SafetyRetractionKind::SafeRedirect),
        );
        if let ContentRef::ImmutableBlob {
            sha256, blob_id, ..
        } = &mut uppercase.content
        {
            *sha256 = sha256.to_ascii_uppercase();
            *blob_id = format!("safety-retracted-content-{}", &sha256[..32]);
            let message_digest = crate::model_egress::short_digest(b"msg-1");
            uppercase.envelope_id = format!("safety-retracted-{message_digest}-{sha256}");
        }
        assert!(!is_safety_retraction_placeholder_envelope(&uppercase));
    }

    #[test]
    fn retract_message_clears_metadata_and_placeholder_check_rejects_non_empty_fields() {
        use crate::chat::{ChatMessage, ChatRole, SafetyRetractionKind, SentModelOutput};
        let mut message = ChatMessage::text("m-1", ChatRole::Assistant, "secret");
        message.tool_call_id = Some("call-1".into());
        message.tool_ok = Some(true);
        message.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);
        message.authorization = Some(desk_agent_protocol::agent_event::ToolAuthorization {
            authority: desk_agent_protocol::agent_event::ToolAuthority::OwnerApproval,
            concrete_call_reviewed: true,
        });
        message.background_task_id = Some("bg-1".into());
        message.sent_model_output = Some(SentModelOutput::Identical);
        message.review_feedback = Some("private".into());
        retract_message_in_place(&mut message, SafetyRetractionKind::PolicyBlocked);
        assert!(message.tool_call_id.is_none());
        assert!(message.tool_ok.is_none());
        assert!(message.tool_status.is_none());
        assert!(message.authorization.is_none());
        assert!(message.background_task_id.is_none());
        assert!(message.sent_model_output.is_none());
        assert!(message.review_feedback.is_none());
        assert!(is_safety_retraction_placeholder_message(&message));

        let mut with_feedback = message.clone();
        with_feedback.review_feedback = Some("private".into());
        assert!(!is_safety_retraction_placeholder_message(&with_feedback));

        let mut with_root = message;
        with_root
            .stored_roots
            .push(crate::model_content::StoredRoot {
                label: build_retraction_placeholder_envelope(
                    "root-1",
                    retraction_placeholder_text(SafetyRetractionKind::PolicyBlocked),
                ),
                proof: None,
            });
        assert!(!is_safety_retraction_placeholder_message(&with_root));
    }
}
