//! Fail-closed projection of AI Agent messages into one exact model sink.
//!
//! Provider dialects are deliberately downstream of this module. A caller must
//! first authorize every dynamic message payload, then hand the returned request
//! to the HTTP model seam. The `data_envelope` field itself is server metadata and
//! is never serialized by a provider adapter.

use std::collections::{BTreeSet, HashSet};

use desk_agent_protocol::data_lineage::{
    ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance, DestinationIdentity,
    RetentionBoundary, Sensitivity,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::chat::{ChatMessage, ChatRole, ModelTurn, ToolCall, ToolCallRef};
use crate::seam::ModelRequest;
use crate::sink_authorizer::{
    ExportDataAuthorization, MAX_SINK_BYTES, SinkAuthorizationError, SinkInput,
    SinkProjectionAudit, authorize_export,
};

mod lineage;
pub(crate) use lineage::is_public_system_prompt;
mod input_snapshot;
mod issue_reply;
mod native_output;
pub use input_snapshot::{
    ModelOutputInputRef, NativeModelInputEntry, NativeModelInputExport, NativeModelInputSnapshot,
};
pub use issue_reply::authorize_issue_delivery;
pub(crate) use issue_reply::validate_issue_reply_messages;
pub use lineage::{
    InvalidModelInputLineage, ModelInputLineage, is_audited_public_system_prompt,
    model_output_message_envelope, project_model_input_lineage,
    project_model_input_lineage_entries, validate_model_input_lineage,
    validate_model_output_lineage,
};
pub use native_output::{
    NativeModelOutputEvidence, NativeModelOutputSources, model_output_label_sha256,
    sink_metadata_sha256, sink_metadata_size,
};

const MODEL_EXPORT_AUTHORIZATION_TTL_MS: u64 = 5 * 60 * 1000;
pub(crate) const MODEL_CALL_RETENTION_HEADROOM_MS: u64 = 60 * 1000;

#[derive(Debug, Clone)]
pub struct ModelEgressPolicy {
    pub destination: DestinationIdentity,
    /// Server-authoritative read tool names selected by the user for this turn.
    pub selected_source_tools: BTreeSet<String>,
    /// Stable id for the user's explicit context-selection + send action.
    pub export_authorization_id: String,
    pub now_unix_ms: u64,
    pub byte_cap: usize,
    /// A permission continuation may carry an optional reusable-result projection.
    /// Its deadline is checked independently of the durable authorization.
    pub permission_resume: bool,
}

#[derive(Debug, Clone)]
pub struct AuthorizedModelRequest {
    /// The original request and source labels. Provider dialects serialize its
    /// unchanged payload; actual admitted sink labels are recorded separately.
    pub request: ModelRequest,
    pub audit: SinkProjectionAudit,
    /// Exact projected inputs used to preserve output sensitivity and provenance.
    pub input_envelopes: Vec<DataEnvelope>,
    pub input_exports: Vec<NativeModelInputExport>,
    /// Roots of stored text the admitted messages repeat.
    pub stored_roots: Vec<crate::model_content::StoredRoot>,
}

impl AuthorizedModelRequest {
    pub fn input_snapshot(&self) -> Result<NativeModelInputSnapshot, &'static str> {
        NativeModelInputSnapshot::capture_with_roots(
            &self.audit,
            &self.input_envelopes,
            &self.input_exports,
            &self.stored_roots,
        )
    }
}

/// Stored roots of the admitted messages that their own labels cite, once
/// each. A root a message carries but its label does not cite is dropped.
fn admitted_stored_roots(messages: &[ChatMessage]) -> Vec<crate::model_content::StoredRoot> {
    let mut roots = std::collections::BTreeMap::new();
    for message in messages {
        let Some(label) = &message.data_envelope else {
            continue;
        };
        for root in &message.stored_roots {
            if label
                .provenance
                .source_envelope_ids
                .contains(&root.label.envelope_id)
            {
                roots
                    .entry(root.label.envelope_id.clone())
                    .or_insert_with(|| root.clone());
            }
        }
    }
    roots.into_values().collect()
}

/// Whether data sent to the `previous` model may follow the conversation to
/// the `current` one: both are models of the same gateway family, the part of
/// the connection id before its first `:`. Every connection of that family is
/// configured by the owner or an administrator, and the host resolves and
/// validates `current` for the conversation's subject before any request, so
/// a model, profile, endpoint, credential or connection change keeps the
/// conversation. Another family (such as the approval gateway) and every
/// non-model recipient stay apart. Delegated work follows its owner's current
/// model by this rule.
pub fn same_gateway(current: &DestinationIdentity, previous: &DestinationIdentity) -> bool {
    match (current, previous) {
        (
            DestinationIdentity::Model {
                connection_id: current,
                ..
            },
            DestinationIdentity::Model {
                connection_id: previous,
                ..
            },
        ) => gateway_family(current) == gateway_family(previous),
        _ => false,
    }
}

/// Whether `a` and `b` are the same recipient for labels: equal, or models of
/// one gateway family by [`same_gateway`].
pub fn same_recipient(a: &DestinationIdentity, b: &DestinationIdentity) -> bool {
    a == b || same_gateway(a, b)
}

/// Whether `allowed` is exactly one destination, the same recipient as
/// `current`.
pub fn bound_to(allowed: &[DestinationIdentity], current: &DestinationIdentity) -> bool {
    matches!(allowed, [only] if same_recipient(current, only))
}

/// Whether two connection ids belong to one gateway family; see
/// [`same_gateway`].
pub fn same_gateway_family(a: &str, b: &str) -> bool {
    gateway_family(a) == gateway_family(b)
}

fn gateway_family(connection_id: &str) -> &str {
    connection_id
        .split_once(':')
        .map_or(connection_id, |(family, _)| family)
}

/// The gateway part of a model destination, in one canonical form, for
/// stored values that are matched by equality.
pub fn gateway_identity(destination: &DestinationIdentity) -> Option<String> {
    match destination {
        DestinationIdentity::Model {
            connection_id,
            connection_revision,
            ..
        } => serde_json::to_string(&serde_json::json!({
            "connection_id": connection_id,
            "connection_revision": connection_revision,
        }))
        .ok(),
        _ => None,
    }
}

impl ModelEgressPolicy {
    /// A persisted receipt remains readable by the model that requested the
    /// exact tool call. This does not authorize another device invocation.
    pub(crate) fn history_export_ids(&self, messages: &[ChatMessage]) -> HashSet<String> {
        let mut issuing_envelopes: std::collections::HashMap<(&str, &str), Option<&DataEnvelope>> =
            std::collections::HashMap::new();
        let mut exports = HashSet::new();
        for message in messages {
            if is_provider_output(message)
                && let Some(source) = message.data_envelope.as_ref()
                && let Some(call_id) = message.tool_call_id.as_deref()
                && let Some(&Some(authority)) =
                    issuing_envelopes.get(&(call_id, source.provenance.source_tool_name.as_str()))
                && authority.validate().is_ok()
                && self.has_gateway_authority(authority)
                && source.validate().is_ok()
                && (source.allowed_destinations.is_empty() || self.has_gateway_authority(source))
            {
                exports.insert(message.message_id.clone());
            }
            if message.role == ChatRole::Assistant {
                let parent_envelope = message.data_envelope.as_ref();
                for call in &message.tool_calls {
                    issuing_envelopes
                        .entry((call.id.as_str(), call.name.as_str()))
                        .or_insert(parent_envelope);
                }
            }
        }
        exports
    }

    pub(crate) fn retained_history_ids(&self, messages: &[ChatMessage]) -> HashSet<String> {
        // Only this ephemeral, rebuilt operation-reference catalog may expire.
        // Persisted facts must either be authorized in full or block the request.
        messages
            .iter()
            .filter(|message| {
                !(self.permission_resume
                    && message.role == ChatRole::System
                    && message.data_envelope.as_ref().is_some_and(|envelope| {
                        envelope.provenance.source_tool_name
                            == crate::model_message_labels::ServerResultSource::ReusableProviderResults.as_str()
                            && envelope_expires_by(
                                envelope,
                                self.now_unix_ms
                                    .saturating_add(MODEL_CALL_RETENTION_HEADROOM_MS),
                            )
                    }))
            })
            .map(|message| message.message_id.clone())
            .collect()
    }

    /// Data sent to any model of the current gateway family may reach the
    /// current destination; model capabilities are checked separately.
    fn same_gateway(&self, destination: &DestinationIdentity) -> bool {
        same_gateway(&self.destination, destination)
    }

    pub(crate) fn has_gateway_authority(&self, envelope: &DataEnvelope) -> bool {
        envelope
            .allowed_destinations
            .iter()
            .any(|destination| self.same_gateway(destination))
    }

    pub fn authorize_request(
        &self,
        request: ModelRequest,
    ) -> Result<AuthorizedModelRequest, ModelEgressError> {
        let history_exports = match request.authorization_history.as_deref() {
            Some(history) => self.history_export_ids(history),
            None => self.history_export_ids(&request.messages),
        };
        self.authorize_request_with_exports(request, &history_exports)
    }

    pub(crate) fn authorize_request_with_history(
        &self,
        request: ModelRequest,
        history: &[ChatMessage],
    ) -> Result<AuthorizedModelRequest, ModelEgressError> {
        self.authorize_request_with_exports(request, &self.history_export_ids(history))
    }

    pub(crate) fn authorize_request_with_exports(
        &self,
        mut request: ModelRequest,
        history_exports: &HashSet<String>,
    ) -> Result<AuthorizedModelRequest, ModelEgressError> {
        self.destination
            .validate()
            .map_err(|error| ModelEgressError::InvalidPolicy(error.to_string()))?;
        if self.export_authorization_id.trim().is_empty()
            || self.byte_cap == 0
            || self.byte_cap > MAX_SINK_BYTES
        {
            return Err(ModelEgressError::InvalidPolicy(
                "invalid export authorization id or byte cap".into(),
            ));
        }
        let retained = self.retained_history_ids(&request.messages);
        request
            .messages
            .retain(|message| retained.contains(&message.message_id));
        let mut projected_envelopes = Vec::with_capacity(request.messages.len());
        let mut input_exports = Vec::new();
        let mut payloads = Vec::with_capacity(request.messages.len());
        for message in &request.messages {
            let retracted = match message.safety_review_status {
                Some(crate::chat::MessageSafetyReviewStatus::Pending) => {
                    let permitted = request.use_case == crate::model_profile::ModelUseCase::Agent
                        && request
                            .speculative_input_permit
                            .as_ref()
                            .is_some_and(|permit| permit.message_id == message.message_id);
                    if !permitted {
                        return Err(ModelEgressError::PendingSafetyReview {
                            message_id: message.message_id.clone(),
                        });
                    }
                    false
                }
                Some(crate::chat::MessageSafetyReviewStatus::Retracted(_)) => {
                    if !crate::content_safety::is_safety_retraction_placeholder_message(message) {
                        return Err(ModelEgressError::InvalidRetractionPlaceholder {
                            message_id: message.message_id.clone(),
                        });
                    }
                    true
                }
                None => false,
            };
            let bytes = message_content_bytes(message)?;
            let source = match message.data_envelope.clone() {
                Some(envelope) => envelope,
                // Instructions built as public are public. A System message
                // built otherwise, or with sourced text appended, needs the
                // label built from its content.
                None if message.role == ChatRole::System
                    && message.public_instructions
                    && message.content_sources.is_server_only() =>
                {
                    Self::public_system_envelope(&self.destination, &message.message_id, &bytes)?
                }
                None => {
                    return Err(ModelEgressError::MissingEnvelope {
                        message_id: message.message_id.clone(),
                        role: message.role,
                    });
                }
            };

            let has_images = !message.image_data_urls.is_empty();
            if has_images {
                let tool_screen = message.role == ChatRole::Tool
                    && source.provenance.source_tool_name
                        == crate::tool_names::DESKTOP_CAPTURE_SCREEN
                    && (self
                        .selected_source_tools
                        .contains(crate::tool_names::DESKTOP_CAPTURE_SCREEN)
                        || history_exports.contains(&message.message_id)
                        || self.has_gateway_authority(&source))
                    && source.sensitivity == Sensitivity::Sensitive;
                let owner_image = matches!(message.role, ChatRole::User | ChatRole::Tool)
                    && source.provenance.source_provider_id == "ai-agent-user"
                    && source.provenance.source_tool_name
                        == crate::model_message_labels::sources::USER_MESSAGE
                    && matches!(
                        source.sensitivity,
                        Sensitivity::UserContent | Sensitivity::Sensitive
                    )
                    && self.has_gateway_authority(&source);
                if !(tool_screen || owner_image) {
                    return Err(ModelEgressError::ImageNotSupported);
                }
            }

            let projected = if retracted {
                // Keep the persisted placeholder envelope destination-free while
                // binding the transient egress projection to this exact sink.
                let mut placeholder = source;
                placeholder.allowed_destinations = vec![self.destination.clone()];
                placeholder
            } else if source
                .allowed_destinations
                .iter()
                .any(|destination| destination == &self.destination)
            {
                source
            } else {
                if !self.has_gateway_authority(&source)
                    && !(is_provider_output(message)
                        && (self
                            .selected_source_tools
                            .contains(&source.provenance.source_tool_name)
                            || history_exports.contains(&message.message_id)))
                {
                    return Err(ModelEgressError::ExportNotSelected {
                        message_id: message.message_id.clone(),
                        source_tool_name: source.provenance.source_tool_name,
                    });
                }
                let authorization = ExportDataAuthorization {
                    authorization_id: self.export_authorization_id.clone(),
                    source_envelope_ids: vec![source.envelope_id.clone()],
                    destination: self.destination.clone(),
                    max_sensitivity: Sensitivity::Sensitive,
                    expires_at_unix_ms: self
                        .now_unix_ms
                        .saturating_add(MODEL_EXPORT_AUTHORIZATION_TTL_MS),
                    max_bytes: u64::try_from(self.byte_cap)
                        .map_err(|_| ModelEgressError::InvalidPolicy("byte cap overflow".into()))?,
                };
                let exported_id = model_export_envelope_id(
                    &authorization.authorization_id,
                    &source.envelope_id,
                    &message.message_id,
                );
                let (mut exported, transformation) =
                    authorize_export(&source, &exported_id, &authorization, self.now_unix_ms)
                        .map_err(ModelEgressError::Sink)?;
                input_exports.push(
                    NativeModelInputExport::from_envelope(
                        message.message_id.clone(),
                        &source,
                        transformation.clone(),
                    )
                    .map_err(|error| ModelEgressError::InvalidDerivedEnvelope(error.into()))?,
                );
                // Persist the identity-preserving export edge in the projected
                // label; the original source retains its own ancestry.
                exported.provenance.source_envelope_ids = transformation.input_envelope_ids;
                exported
                    .validate()
                    .map_err(|error| ModelEgressError::InvalidDerivedEnvelope(error.to_string()))?;
                exported
            };
            projected_envelopes.push(projected);
            payloads.push(bytes);
        }

        let image_urls = request
            .messages
            .iter()
            .flat_map(|message| message.image_data_urls.iter().map(String::as_str));
        crate::image_input::validate_image_request(image_urls)
            .map_err(|error| ModelEgressError::Encode(error.to_string()))?;
        let inputs = projected_envelopes
            .iter()
            .zip(payloads.iter())
            .map(|(envelope, bytes)| SinkInput {
                envelope,
                bytes: bytes.as_slice(),
            })
            .collect::<Vec<_>>();
        let projection = crate::sink_authorizer::authorize_model_history(
            &self.destination,
            &inputs,
            self.now_unix_ms,
            self.byte_cap,
        )
        .map_err(ModelEgressError::Sink)?;

        let stored_roots = admitted_stored_roots(&request.messages);
        Ok(AuthorizedModelRequest {
            request,
            audit: projection.audit,
            input_envelopes: projected_envelopes,
            input_exports,
            stored_roots,
        })
    }

    pub fn derive_model_output_envelope(
        &self,
        turn: &ModelTurn,
        inputs: &[DataEnvelope],
    ) -> Result<DataEnvelope, ModelEgressError> {
        if inputs.is_empty() {
            return Err(ModelEgressError::EmptyInputs);
        }
        for input in inputs {
            input
                .validate()
                .map_err(|error| ModelEgressError::InvalidDerivedEnvelope(error.to_string()))?;
        }
        let bytes = model_turn_content_bytes(turn)?;
        if bytes.is_empty() {
            return Err(ModelEgressError::EmptyModelOutput);
        }
        let sensitivity = inputs
            .iter()
            .map(|input| input.sensitivity)
            .max()
            .ok_or(ModelEgressError::EmptyInputs)?;

        let mut allowed: BTreeSet<DestinationIdentity> =
            inputs[0].allowed_destinations.iter().cloned().collect();
        for input in &inputs[1..] {
            let next: BTreeSet<_> = input.allowed_destinations.iter().cloned().collect();
            allowed = allowed.intersection(&next).cloned().collect();
        }
        if !allowed.contains(&self.destination) {
            return Err(ModelEgressError::DerivedDestinationLost);
        }

        let mut source_ids = Vec::with_capacity(inputs.len());
        let mut seen = HashSet::new();
        let retention = RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: true,
        };
        for input in inputs {
            if seen.insert(input.envelope_id.as_str()) {
                source_ids.push(input.envelope_id.clone());
            }
        }
        let digest_sha256 = hex_digest(&bytes);
        // Equal text can be produced from different sources in the same clock tick.
        // Bind the immutable output identity to the full input identities as well.
        let input_identities: Vec<_> = inputs.iter().map(|input| &input.envelope_id).collect();
        let identity = serde_json::to_vec(&(
            "model-output-v1",
            &self.export_authorization_id,
            &self.destination,
            &digest_sha256,
            &input_identities,
            self.now_unix_ms,
        ))
        .map_err(|error| ModelEgressError::Encode(error.to_string()))?;
        let envelope = DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: format!("model-output-{}", short_digest(&identity)),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("model-response-{}", short_digest(&bytes)),
                sha256: digest_sha256.clone(),
                size_bytes: bytes.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "external-model".into(),
                source_tool_name: crate::model_message_labels::sources::MODEL_RESPONSE.into(),
                source_object_id: Some(short_digest(format!("{:?}", self.destination).as_bytes())),
                source_envelope_ids: source_ids,
            },
            sensitivity,
            allowed_destinations: allowed.into_iter().collect(),
            retention,
        };
        envelope
            .validate()
            .map_err(|error| ModelEgressError::InvalidDerivedEnvelope(error.to_string()))?;
        Ok(envelope)
    }

    pub(crate) fn public_system_envelope(
        destination: &DestinationIdentity,
        message_id: &str,
        bytes: &[u8],
    ) -> Result<DataEnvelope, ModelEgressError> {
        if bytes.is_empty() {
            return Err(ModelEgressError::EmptySystemPrompt);
        }
        let digest_sha256 = hex_digest(bytes);
        let envelope = DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            // A system message can evolve as the runtime discloses capabilities.
            // Its immutable label must distinguish those content revisions.
            envelope_id: format!(
                "system-prompt-{}-{digest_sha256}",
                short_digest(message_id.as_bytes())
            ),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("system-prompt-content-{}", short_digest(bytes)),
                sha256: digest_sha256.clone(),
                size_bytes: bytes.len() as u64,
                media_type: "text/plain;charset=utf-8".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "ai-agent-runtime".into(),
                source_tool_name: crate::model_message_labels::sources::SYSTEM_PROMPT.into(),
                source_object_id: Some(message_id.to_string()),
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Public,
            allowed_destinations: vec![destination.clone()],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: false,
            },
        };
        envelope
            .validate()
            .map_err(|error| ModelEgressError::InvalidDerivedEnvelope(error.to_string()))?;
        Ok(envelope)
    }
}

pub(crate) fn entry_expires_by(entry: &NativeModelInputEntry, cutoff_unix_ms: u64) -> bool {
    entry
        .effective_retention()
        .expires_at_unix_ms
        .is_some_and(|expiry| expiry <= cutoff_unix_ms)
}

pub(crate) fn envelope_expires_by(envelope: &DataEnvelope, cutoff_unix_ms: u64) -> bool {
    envelope
        .retention
        .expires_at_unix_ms
        .is_some_and(|expiry| expiry <= cutoff_unix_ms)
        || matches!(
            &envelope.content,
            ContentRef::EphemeralObservation {
                expires_at_unix_ms,
                ..
            } if *expires_at_unix_ms <= cutoff_unix_ms
        )
}

#[derive(Serialize)]
struct AgentPayload<'a, T> {
    text: &'a str,
    tool_calls: &'a [T],
}

pub fn message_content_bytes(message: &ChatMessage) -> Result<Vec<u8>, ModelEgressError> {
    if !message.image_data_urls.is_empty() && !message.tool_calls.is_empty() {
        return Err(ModelEgressError::ImageNotSupported);
    }
    if message.tool_calls.is_empty() {
        message_payload_bytes_multi(
            &message.text,
            message.image_data_urls.iter().map(String::as_str),
        )
    } else {
        serde_json::to_vec(&AgentPayload::<ToolCallRef> {
            text: &message.text,
            tool_calls: &message.tool_calls,
        })
        .map_err(|error| ModelEgressError::Encode(error.to_string()))
    }
}

/// Return the exact bytes bound by a message's `DataEnvelope`.
///
/// Text-only messages intentionally retain their historical raw-text encoding.
/// Image-bearing messages use a tagged, length-delimited encoding with fixed-size
/// digests per validated image (`media_type`, `decoded_bytes`, and SHA-256 of the
/// data URL) so multi-image requests stay well within [`MAX_SINK_BYTES`] without
/// copying megabytes of base64 into sink audit buffers.
pub fn message_payload_bytes(
    text: &str,
    image_data_url: Option<&str>,
) -> Result<Vec<u8>, ModelEgressError> {
    message_payload_bytes_multi(text, image_data_url)
}

/// Variant of [`message_payload_bytes`] supporting zero or more vision images.
pub fn message_payload_bytes_multi<'a>(
    text: &str,
    image_data_urls: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<u8>, ModelEgressError> {
    let mut urls = image_data_urls.into_iter().peekable();
    if urls.peek().is_none() {
        return Ok(text.as_bytes().to_vec());
    }

    const IMAGE_PAYLOAD_TAG: &[u8] = b"lad-model-image-v2\0";
    let text_len = u64::try_from(text.len())
        .map_err(|_| ModelEgressError::Encode("message text is too large".into()))?;
    let mut payload = Vec::with_capacity(
        IMAGE_PAYLOAD_TAG
            .len()
            .saturating_add(std::mem::size_of::<u64>())
            .saturating_add(text.len())
            .saturating_add(std::mem::size_of::<u64>()),
    );
    payload.extend_from_slice(IMAGE_PAYLOAD_TAG);
    payload.extend_from_slice(&text_len.to_le_bytes());
    payload.extend_from_slice(text.as_bytes());
    let count_pos = payload.len();
    payload.extend_from_slice(&0u64.to_le_bytes());
    let mut count = 0u64;
    for url in urls {
        let info = crate::image_input::validate_image_data_url(url)
            .map_err(|error| ModelEgressError::Encode(error.to_string()))?;
        let digest = Sha256::digest(url.as_bytes());
        let media_len = u64::try_from(info.media_type.len())
            .map_err(|_| ModelEgressError::Encode("image media type is too large".into()))?;
        let decoded_len = u64::try_from(info.decoded_bytes)
            .map_err(|_| ModelEgressError::Encode("message image is too large".into()))?;
        payload.extend_from_slice(&media_len.to_le_bytes());
        payload.extend_from_slice(info.media_type.as_bytes());
        payload.extend_from_slice(&decoded_len.to_le_bytes());
        payload.extend_from_slice(&digest);
        count = count
            .checked_add(1)
            .ok_or_else(|| ModelEgressError::Encode("too many images".into()))?;
    }
    payload[count_pos..count_pos + 8].copy_from_slice(&count.to_le_bytes());
    Ok(payload)
}

pub fn model_turn_content_bytes(turn: &ModelTurn) -> Result<Vec<u8>, ModelEgressError> {
    if turn.tool_calls.is_empty() {
        Ok(turn.text.as_bytes().to_vec())
    } else {
        serde_json::to_vec(&AgentPayload::<ToolCall> {
            text: &turn.text,
            tool_calls: &turn.tool_calls,
        })
        .map_err(|error| ModelEgressError::Encode(error.to_string()))
    }
}

/// Identity of an authorized projection, not an export permission by itself.
pub fn model_export_envelope_id(
    authorization_id: &str,
    source_id: &str,
    message_id: &str,
) -> String {
    format!(
        "model-export-{}",
        short_digest(format!("{authorization_id}:{source_id}:{message_id}").as_bytes())
    )
}

pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn short_digest(bytes: &[u8]) -> String {
    hex_digest(bytes)[..32].to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelEgressError {
    InvalidPolicy(String),
    MissingEnvelope {
        message_id: String,
        role: ChatRole,
    },
    PendingSafetyReview {
        message_id: String,
    },
    InvalidRetractionPlaceholder {
        message_id: String,
    },
    ExportNotSelected {
        message_id: String,
        source_tool_name: String,
    },
    ImageNotSupported,
    EmptySystemPrompt,
    EmptyInputs,
    EmptyModelOutput,
    DerivedDestinationLost,
    Encode(String),
    InvalidDerivedEnvelope(String),
    Sink(SinkAuthorizationError),
}

impl ModelEgressError {
    /// Expose a closed error category without disclosing envelope metadata.
    pub fn agent_error(&self) -> desk_agent_protocol::AgentError {
        use desk_agent_protocol::AgentErrorKind;
        let (kind, message) = match self {
            Self::Sink(
                SinkAuthorizationError::ByteCapExceeded | SinkAuthorizationError::TooManyItems,
            ) => (
                AgentErrorKind::OutputLimitExceeded,
                "The AI model context exceeds the audit capacity limit.",
            ),
            Self::ExportNotSelected { .. } => (
                AgentErrorKind::PermissionDenied,
                "A context item's model-export authorization could not be established. This does not mean the device operation was denied or did not execute.",
            ),
            Self::PendingSafetyReview { .. } => (
                AgentErrorKind::PermissionDenied,
                "A message is still awaiting content safety review.",
            ),
            Self::InvalidRetractionPlaceholder { .. } => (
                AgentErrorKind::PermissionDenied,
                "A retracted message placeholder failed integrity validation.",
            ),
            Self::DerivedDestinationLost
            | Self::Sink(
                SinkAuthorizationError::DestinationNotAllowed
                | SinkAuthorizationError::SecretExternalEgressDenied
                | SinkAuthorizationError::ExpiredEnvelope
                | SinkAuthorizationError::ExportSourceNotAuthorized
                | SinkAuthorizationError::ExportSensitivityExceeded,
            ) => (
                AgentErrorKind::PermissionDenied,
                "The selected context is not authorized for the current AI model.",
            ),
            _ => (
                AgentErrorKind::Internal,
                "The AI model context could not be audited safely.",
            ),
        };
        desk_agent_protocol::AgentError {
            kind,
            message: message.into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        }
    }
}

impl std::fmt::Display for ModelEgressError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPolicy(error) => write!(formatter, "invalid model egress policy: {error}"),
            Self::MissingEnvelope { message_id, role } => write!(
                formatter,
                "message {message_id} with role {role:?} has no DataEnvelope"
            ),
            Self::PendingSafetyReview { message_id } => write!(
                formatter,
                "message {message_id} is awaiting content safety review"
            ),
            Self::InvalidRetractionPlaceholder { message_id } => write!(
                formatter,
                "retracted message {message_id} failed placeholder validation"
            ),
            Self::ExportNotSelected {
                message_id,
                source_tool_name,
            } => write!(
                formatter,
                "message {message_id} from {source_tool_name} is not selected for model export"
            ),
            Self::ImageNotSupported => {
                formatter.write_str("image egress is not enabled for AI Agent Stage 1")
            }
            Self::EmptySystemPrompt => formatter.write_str("system prompt is empty"),
            Self::EmptyInputs => formatter.write_str("model output has no source envelopes"),
            Self::EmptyModelOutput => formatter.write_str("model output is empty"),
            Self::DerivedDestinationLost => {
                formatter.write_str("derived output lost the current model destination")
            }
            Self::Encode(error) => write!(formatter, "encode model content: {error}"),
            Self::InvalidDerivedEnvelope(error) => {
                write!(formatter, "invalid derived DataEnvelope: {error}")
            }
            Self::Sink(error) => write!(formatter, "model sink denied: {error}"),
        }
    }
}

impl std::error::Error for ModelEgressError {}

/// The label of the model output whose exact tool call produced provider
/// output `message`, among the messages before it. A provider result is
/// delivered to the model under that output's authority.
pub(crate) fn issuing_call_label<'a>(
    earlier: &'a [ChatMessage],
    message: &ChatMessage,
) -> Option<&'a DataEnvelope> {
    if !is_provider_output(message) {
        return None;
    }
    let source = message.data_envelope.as_ref()?;
    let call_id = message.tool_call_id.as_ref()?;
    earlier
        .iter()
        .find(|parent| {
            parent.role == ChatRole::Assistant
                && parent.tool_calls.iter().any(|call| {
                    &call.id == call_id && call.name == source.provenance.source_tool_name
                })
        })?
        .data_envelope
        .as_ref()
}

fn is_provider_output(message: &ChatMessage) -> bool {
    message.role == ChatRole::Tool
        || (message.role == ChatRole::UntrustedOutput
            && message
                .tool_call_id
                .as_ref()
                .is_some_and(|id| !id.is_empty())
            && message
                .background_task_id
                .as_ref()
                .is_some_and(|id| !id.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{StopReason, TokenUsage};
    use crate::prompt::ResponseFormatSpec;
    use crate::sink_authorizer::{DefaultSinkAuthorizer, SinkAuthorizer};

    fn destination() -> DestinationIdentity {
        DestinationIdentity::Model {
            connection_id: "oss-ai-gateway:1".into(),
            connection_revision: 7,
            model_id: "fake-model".into(),
            profile_revision: 9,
        }
    }

    fn envelope(
        id: &str,
        tool: &str,
        bytes: &[u8],
        sensitivity: Sensitivity,
        destinations: Vec<DestinationIdentity>,
    ) -> DataEnvelope {
        let digest_sha256 = hex_digest(bytes);
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.into(),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("blob-{id}"),
                sha256: digest_sha256.clone(),
                size_bytes: bytes.len() as u64,
                media_type: "text/plain".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "test-provider".into(),
                source_tool_name: tool.into(),
                source_object_id: None,
                source_envelope_ids: Vec::new(),
            },
            sensitivity,
            allowed_destinations: destinations,
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        }
    }

    fn message(
        id: &str,
        role: ChatRole,
        text: &str,
        envelope: Option<DataEnvelope>,
    ) -> ChatMessage {
        let mut message = ChatMessage::text(id, role, text);
        message.data_envelope = envelope;
        message
    }

    fn policy(selected: &[&str]) -> ModelEgressPolicy {
        ModelEgressPolicy {
            destination: destination(),
            selected_source_tools: selected.iter().map(|value| (*value).into()).collect(),
            export_authorization_id: "explicit-user-context-selection".into(),
            now_unix_ms: 100,
            byte_cap: MAX_SINK_BYTES,
            permission_resume: false,
        }
    }

    #[test]
    fn delegated_work_follows_the_owner_model_within_its_gateway_family() {
        let model = |revision: u64, model: &str, profile: i64| DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: revision,
            model_id: model.into(),
            profile_revision: profile,
        };
        let connection = |id: &str| DestinationIdentity::Model {
            connection_id: id.into(),
            connection_revision: 1,
            model_id: "a".into(),
            profile_revision: 1,
        };
        assert!(same_gateway(&model(1, "a", 1), &model(1, "b", 2)));
        // A new endpoint or credential keeps the conversation.
        assert!(same_gateway(&model(1, "a", 1), &model(2, "a", 1)));
        // So does another connection of the same family.
        assert!(same_gateway(
            &connection("manager-ai-gateway:7"),
            &connection("manager-ai-gateway:3")
        ));
        assert!(same_gateway(
            &connection("oss-ai-gateway:1:new-instance"),
            &connection("oss-ai-gateway:1:old-instance")
        ));
        // Another gateway family and non-model recipients stay apart.
        assert!(!same_gateway(
            &connection("oss-ai-gateway:1:instance"),
            &connection("oss-approval-gateway:1:instance")
        ));
        assert!(!same_gateway(
            &connection("oss-ai-gateway:1:instance"),
            &DestinationIdentity::WebResearch {
                connector_id: "web".into()
            }
        ));
        assert_eq!(
            gateway_identity(&model(1, "a", 1)),
            gateway_identity(&model(1, "b", 7))
        );
        assert_ne!(
            gateway_identity(&model(1, "a", 1)),
            gateway_identity(&model(2, "a", 1))
        );
        assert_eq!(
            gateway_identity(&DestinationIdentity::WebResearch {
                connector_id: "web".into()
            }),
            None
        );
    }

    #[test]
    fn issue_delivery_requires_every_input_to_allow_the_exact_audience() {
        use crate::sink_authorizer::SinkInput;
        use desk_agent_protocol::data_lineage::ExternalIssueAudience;

        let issue = |issue_id, audience| DestinationIdentity::ExternalIssue {
            connection_id: "gitea-test".into(),
            instance_sha256: "a".repeat(64),
            account_id: 1,
            repository_id: 2,
            issue_id,
            audience,
        };
        let original = issue(3, ExternalIssueAudience::Private);
        let work_item = envelope(
            "issue-context",
            "issue_read",
            b"Frozen issue",
            Sensitivity::UserContent,
            vec![destination(), original.clone()],
        );
        let report = ModelTurn {
            text: "Frozen reply".into(),
            ..Default::default()
        };
        let policy = policy(&[]);
        let authorize = |target: &DestinationIdentity, derived: &DataEnvelope| {
            DefaultSinkAuthorizer.authorize(
                target,
                &[SinkInput {
                    envelope: derived,
                    bytes: report.text.as_bytes(),
                }],
                100,
                MAX_SINK_BYTES,
            )
        };
        let derived = policy
            .derive_model_output_envelope(&report, std::slice::from_ref(&work_item))
            .unwrap();
        assert!(authorize(&original, &derived).is_ok());
        for target in [
            issue(4, ExternalIssueAudience::Private),
            issue(3, ExternalIssueAudience::Public),
        ] {
            assert_eq!(
                authorize(&target, &derived).unwrap_err(),
                SinkAuthorizationError::DestinationNotAllowed
            );
        }

        let device_only = envelope(
            "device-evidence",
            "terminal_read_output",
            b"Private log",
            Sensitivity::Sensitive,
            vec![destination()],
        );
        let mixed = policy
            .derive_model_output_envelope(&report, &[work_item, device_only])
            .unwrap();
        assert_eq!(
            authorize(&original, &mixed).unwrap_err(),
            SinkAuthorizationError::DestinationNotAllowed
        );
    }

    #[test]
    fn issue_reply_uses_fixed_instructions_and_rechecks_the_original_source_expiry() {
        let access = crate::external_tools::IssueAccess {
            connection_ref: "gitea-test".into(),
            target: crate::external_tools::IssueTarget {
                platform: desk_agent_protocol::external_tools::IssuePlatform::Gitea,
                instance: "https://forge.test/".into(),
                account_id: 1,
                repository_id: 2,
                owner: "org".into(),
                repository: "project".into(),
                issue_number: 3,
                issue_id: 3,
                private: true,
                internal: false,
            },
        };
        let issue = access.target.destination(access.connection_ref.clone());
        let origin = crate::issue_reply::ReplyOrigin {
            actor_id: "owner".into(),
            root_conversation_id: "root".into(),
            request_id: "request-a".into(),
            execution_conversation_id: "issue-work".into(),
            tool_call_id: "publish-1".into(),
            input_revision: 1,
            control_revision: 0,
            authorization_id: "grant-a".into(),
            authorization_revision: 1,
        };
        let mut label = envelope(
            "issue-context",
            "issue_read",
            b"Original issue",
            Sensitivity::UserContent,
            vec![destination(), issue.clone()],
        );
        let expiry = 120_000;
        label.retention.expires_at_unix_ms = Some(expiry);
        let material = message(
            "issue-material",
            ChatRole::UntrustedOutput,
            "Original issue",
            Some(label),
        );
        let policy = policy(&[]);
        let request = policy
            .prepare_issue_reply_call(origin.clone(), access.clone(), vec![material.clone()])
            .unwrap();
        let export_id = crate::issue_reply::publication_export_id(&origin, &access);
        assert_ne!(policy.export_authorization_id, export_id);
        assert_eq!(request.issue_reply.as_ref().unwrap().origin(), &origin);
        assert_eq!(request.issue_reply.as_ref().unwrap().access(), &access);
        for change in 0..6 {
            let mut altered = request.clone();
            match change {
                0 => altered.context_conversation_id = Some("other-work".into()),
                1 => altered.messages.push(ChatMessage::text(
                    "private",
                    ChatRole::User,
                    "Private history",
                )),
                2 => altered.messages[0].text.push_str(" Extra instruction"),
                3 => altered.compression_identity = Some("summary".into()),
                4 => altered.tools.push(crate::chat::ToolSpec {
                    name: "write".into(),
                    description: "write".into(),
                    parameters_schema: serde_json::json!({}),
                }),
                _ => altered.messages[1].data_envelope = None,
            }
            assert!(
                policy.clone().for_request(&altered).is_err(),
                "case {change}"
            );
        }
        let ordinary = ModelRequest::text_only(Vec::new(), crate::prompt::ResponseFormatSpec::None);
        assert_eq!(
            policy
                .clone()
                .for_request(&ordinary)
                .unwrap()
                .export_authorization_id,
            policy.export_authorization_id
        );
        let policy = policy.for_request(&request).unwrap();
        assert_eq!(policy.export_authorization_id, export_id);
        let prepared = policy.authorize_request(request).unwrap();
        assert!(prepared.request.tools.is_empty());
        assert_eq!(prepared.request.messages.len(), 2);
        assert_eq!(prepared.request.messages[0].role, ChatRole::System);
        assert_eq!(prepared.request.messages[1], material);
        let inputs =
            project_model_input_lineage(&prepared.audit, &prepared.input_envelopes).unwrap();
        assert!(inputs[0].public_system_prompt);
        let turn = ModelTurn {
            text: "Frozen reply".into(),
            ..Default::default()
        };
        let output = policy
            .derive_model_output_envelope(&turn, &prepared.input_envelopes)
            .unwrap();
        let snapshot = prepared.input_snapshot().unwrap();
        let evidence = NativeModelOutputEvidence::from_receipt(
            "physical-call",
            "issue-work",
            &policy.export_authorization_id,
            policy.now_unix_ms,
            200,
            &prepared.audit,
            &inputs,
            &snapshot,
            &output,
        )
        .unwrap();
        let proof = NativeModelOutputSources {
            evidence,
            input_snapshot: snapshot,
        };
        authorize_issue_delivery(&issue, &proof, &output, &turn.text, 300).unwrap();
        assert!(matches!(
            authorize_issue_delivery(&issue, &proof, &output, &turn.text, expiry),
            Err(ModelEgressError::Sink(
                SinkAuthorizationError::ExpiredEnvelope
            ))
        ));
        assert!(matches!(
            authorize_issue_delivery(&issue, &proof, &output, "Changed body!", 300),
            Err(ModelEgressError::Sink(
                SinkAuthorizationError::ContentSizeMismatch
            ))
        ));
    }

    #[test]
    fn long_history_round_trips_audit_and_response_without_dropping_messages() {
        let policy = policy(&[]);
        let messages = (0..300)
            .map(|i| {
                let id = format!("history-{i}");
                message(
                    &id,
                    ChatRole::User,
                    "calculator",
                    Some(envelope(
                        &id,
                        "user-input",
                        b"calculator",
                        Sensitivity::UserContent,
                        vec![destination()],
                    )),
                )
            })
            .collect::<Vec<_>>();
        let request = ModelRequest::text_only(messages.clone(), ResponseFormatSpec::None);
        let authorized = policy.authorize_request(request).unwrap();
        assert_eq!(authorized.request.messages.len(), 300);
        // Ordinary fresh sink exports keep their small-batch restriction.
        let bytes = b"calculator";
        let inputs = authorized
            .input_envelopes
            .iter()
            .map(|envelope| crate::sink_authorizer::SinkInput { envelope, bytes })
            .collect::<Vec<_>>();
        use crate::sink_authorizer::SinkAuthorizer;
        assert!(matches!(
            crate::sink_authorizer::DefaultSinkAuthorizer.authorize(
                &destination(),
                &inputs,
                100,
                MAX_SINK_BYTES
            ),
            Err(SinkAuthorizationError::TooManyItems)
        ));
        let lineage =
            project_model_input_lineage(&authorized.audit, &authorized.input_envelopes).unwrap();
        validate_model_input_lineage(&authorized.audit, &lineage).unwrap();
        let turn = ModelTurn {
            text: "469".into(),
            stop_reason: StopReason::EndTurn,
            ..Default::default()
        };
        let receipt = policy
            .derive_model_output_envelope(&turn, &authorized.input_envelopes)
            .unwrap();
        assert_eq!(receipt.provenance.source_envelope_ids.len(), 300);
        let mut next = authorized.request.messages;
        next.push(message("answer", ChatRole::Assistant, "469", Some(receipt)));
        assert_eq!(
            policy
                .authorize_request(ModelRequest::text_only(next, ResponseFormatSpec::None))
                .unwrap()
                .request
                .messages
                .len(),
            301
        );

        let mut damaged = messages.clone();
        damaged[299].text = "tampered!".into();
        assert!(
            policy
                .authorize_request(ModelRequest::text_only(damaged, ResponseFormatSpec::None))
                .is_err()
        );
        let mut wrong_destination = messages.clone();
        wrong_destination[299]
            .data_envelope
            .as_mut()
            .unwrap()
            .allowed_destinations
            .clear();
        assert!(
            policy
                .authorize_request(ModelRequest::text_only(
                    wrong_destination,
                    ResponseFormatSpec::None
                ))
                .is_err()
        );
        let limited = ModelEgressPolicy {
            byte_cap: 1000,
            ..policy
        };
        let error = limited
            .authorize_request(ModelRequest::text_only(messages, ResponseFormatSpec::None))
            .unwrap_err();
        assert_eq!(
            error.agent_error().kind,
            desk_agent_protocol::AgentErrorKind::OutputLimitExceeded
        );
    }

    #[test]
    fn model_egress_errors_distinguish_capacity_integrity_and_permission() {
        use desk_agent_protocol::AgentErrorKind;
        assert_eq!(
            ModelEgressError::Sink(SinkAuthorizationError::TooManyItems)
                .agent_error()
                .kind,
            AgentErrorKind::OutputLimitExceeded
        );
        assert_eq!(
            ModelEgressError::Sink(SinkAuthorizationError::ContentSizeMismatch)
                .agent_error()
                .kind,
            AgentErrorKind::Internal
        );
        assert_eq!(
            ModelEgressError::Sink(SinkAuthorizationError::DestinationNotAllowed)
                .agent_error()
                .kind,
            AgentErrorKind::PermissionDenied
        );
    }

    #[test]
    fn fenced_background_output_needs_selected_source_labels_and_keeps_its_role() {
        let mut output =
            ChatMessage::untrusted_output("completion", "call", "task", "device result");
        output.data_envelope = Some(envelope(
            "receipt",
            "browser_navigate",
            output.text.as_bytes(),
            Sensitivity::Sensitive,
            vec![],
        ));
        let request = |message| ModelRequest::text_only(vec![message], ResponseFormatSpec::None);
        let authorized = policy(&["browser_navigate"])
            .authorize_request(request(output.clone()))
            .unwrap();
        assert_eq!(
            authorized.request.messages[0].role,
            ChatRole::UntrustedOutput
        );
        assert_eq!(authorized.request.messages[0].text, output.text);
        assert_eq!(
            authorized.request.messages[0].data_envelope,
            output.data_envelope
        );
        assert_eq!(
            authorized.input_envelopes[0].allowed_destinations,
            vec![destination()]
        );
        assert!(
            policy(&[])
                .authorize_request(request(output.clone()))
                .is_err()
        );
        for change in 0..4 {
            let mut invalid = output.clone();
            match change {
                0 => invalid.tool_call_id = None,
                1 => invalid.background_task_id = None,
                2 => invalid.data_envelope.as_mut().unwrap().sensitivity = Sensitivity::Secret,
                _ => invalid.text.push_str("tampered"),
            }
            assert!(
                policy(&["browser_navigate"])
                    .authorize_request(request(invalid))
                    .is_err(),
                "{change}"
            );
        }
    }

    #[test]
    fn selected_original_receipt_is_not_confused_with_a_changed_historical_model_sink() {
        let mut receipt = ChatMessage::tool_result("completion", "call", "original result");
        receipt.turn_id = Some("original-turn".into());
        receipt.data_envelope = Some(envelope(
            "receipt",
            "browser_navigate",
            receipt.text.as_bytes(),
            Sensitivity::Sensitive,
            vec![],
        ));
        let mut current = crate::model_message_labels::model_bound_user_message(
            "current".into(),
            "continue".into(),
            destination(),
        )
        .unwrap();
        current.turn_id = Some("current-turn".into());
        let request = |receipt| {
            ModelRequest::text_only(vec![receipt, current.clone()], ResponseFormatSpec::None)
        };
        let authorized = policy(&["browser_navigate"])
            .authorize_request(request(receipt.clone()))
            .unwrap();
        assert_eq!(authorized.request.messages.len(), 2);
        assert_eq!(authorized.request.messages[0].text, "original result");
        let mut old_destination = destination();
        if let DestinationIdentity::Model { model_id, .. } = &mut old_destination {
            *model_id = "different-old-model".into();
        }
        receipt.data_envelope.as_mut().unwrap().allowed_destinations = vec![old_destination];
        let preserved = policy(&["browser_navigate"])
            .authorize_request(request(receipt))
            .unwrap();
        assert_eq!(preserved.request.messages.len(), 2);
        assert_eq!(preserved.request.messages[0].text, "original result");
        assert_eq!(preserved.request.messages[1], current);
    }

    #[test]
    fn unlabeled_history_blocks_instead_of_silently_discarding_a_turn() {
        let mut old = message("old-user", ChatRole::User, "old private question", None);
        old.turn_id = Some("old-turn".into());
        let mut old_answer = message(
            "old-answer",
            ChatRole::Assistant,
            "old private answer",
            None,
        );
        old_answer.turn_id = old.turn_id.clone();
        let mut current = crate::model_message_labels::model_bound_user_message(
            "new-user".into(),
            "new request".into(),
            destination(),
        )
        .unwrap();
        current.turn_id = Some("new-turn".into());
        let request = ModelRequest::text_only(
            vec![old, old_answer, current.clone()],
            ResponseFormatSpec::None,
        );
        assert!(matches!(
            policy(&[]).authorize_request(request),
            Err(ModelEgressError::MissingEnvelope { .. })
        ));
    }

    #[test]
    fn a_system_message_with_sourced_text_appended_needs_its_own_label() {
        let fixed = ChatMessage::public_system("system", "trusted prompt");
        let request = ModelRequest::text_only(vec![fixed.clone()], ResponseFormatSpec::None);
        assert!(policy(&[]).authorize_request(request).is_ok());
        // A System message not built as public instructions is not public.
        let request = ModelRequest::text_only(
            vec![ChatMessage::text(
                "system",
                ChatRole::System,
                "trusted prompt",
            )],
            ResponseFormatSpec::None,
        );
        assert!(matches!(
            policy(&[]).authorize_request(request),
            Err(ModelEgressError::MissingEnvelope { .. })
        ));
        let mut sourced = fixed;
        crate::runtime_context::append(
            &mut sourced,
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(" device text"))
                .build(),
        );
        let request = ModelRequest::text_only(vec![sourced], ResponseFormatSpec::None);
        assert!(matches!(
            policy(&[]).authorize_request(request),
            Err(ModelEgressError::MissingEnvelope { .. })
        ));
    }

    #[test]
    fn current_and_unattributed_unlabeled_messages_still_fail_closed() {
        for turn_id in [Some("current-turn".into()), None] {
            let mut current = message("user", ChatRole::User, "unlabeled", None);
            current.turn_id = turn_id;
            let request = ModelRequest::text_only(vec![current], ResponseFormatSpec::None);
            assert!(matches!(
                policy(&[]).authorize_request(request),
                Err(ModelEgressError::MissingEnvelope { .. })
            ));
        }
    }

    #[test]
    fn selected_tool_result_is_exported_exactly_and_output_inherits_labels() {
        let destination = destination();
        let question = b"What is selected?";
        let observation = b"A1 = customer total";
        let request = ModelRequest::text_only(
            vec![
                ChatMessage::public_system("system", "trusted prompt"),
                message(
                    "user",
                    ChatRole::User,
                    std::str::from_utf8(question).unwrap(),
                    Some(envelope(
                        "user-envelope",
                        "send-message",
                        question,
                        Sensitivity::UserContent,
                        vec![destination.clone()],
                    )),
                ),
                message(
                    "tool",
                    ChatRole::Tool,
                    std::str::from_utf8(observation).unwrap(),
                    Some(envelope(
                        "read-envelope",
                        "document_inspect_live",
                        observation,
                        Sensitivity::Sensitive,
                        Vec::new(),
                    )),
                ),
            ],
            ResponseFormatSpec::None,
        );
        let policy = policy(&["document_inspect_live"]);
        let authorized = policy.authorize_request(request).unwrap();
        assert_eq!(authorized.audit.envelope_ids.len(), 3);
        let inputs =
            project_model_input_lineage(&authorized.audit, &authorized.input_envelopes).unwrap();
        assert_eq!(inputs[2].source_envelope_ids, ["read-envelope"]);
        assert_ne!(inputs[2].envelope_id, "read-envelope");
        assert_eq!(inputs[2].size_bytes, observation.len() as u64);
        assert_eq!(authorized.request.messages[2].text.as_bytes(), observation);
        let reprojection = policy
            .authorize_request(authorized.request.clone())
            .unwrap();
        assert_eq!(
            reprojection.input_envelopes[2],
            authorized.input_envelopes[2]
        );

        assert!(matches!(
            authorized.input_envelopes[0].content,
            ContentRef::ImmutableBlob { .. }
        ));
        assert_eq!(
            authorized.input_envelopes[0].retention.expires_at_unix_ms,
            None
        );
        assert_eq!(
            authorized.input_envelopes[2].allowed_destinations,
            vec![destination.clone()]
        );
        assert_eq!(
            authorized.request.messages[2]
                .data_envelope
                .as_ref()
                .unwrap()
                .envelope_id,
            "read-envelope"
        );
        assert!(
            authorized.request.messages[2]
                .data_envelope
                .as_ref()
                .unwrap()
                .allowed_destinations
                .is_empty()
        );

        let turn = ModelTurn {
            text: "The selected cell contains a customer total.".into(),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            ..Default::default()
        };
        let derived = policy
            .derive_model_output_envelope(&turn, &authorized.input_envelopes)
            .unwrap();

        assert_eq!(derived.sensitivity, Sensitivity::Sensitive);
        assert_eq!(derived.allowed_destinations, vec![destination]);
        assert!(
            derived
                .provenance
                .source_envelope_ids
                .contains(&"read-envelope".to_string())
                || derived
                    .provenance
                    .source_envelope_ids
                    .iter()
                    .any(|id| id.starts_with("model-export-"))
        );
    }

    #[test]
    fn public_system_marker_requires_the_full_canonical_public_label() {
        let policy = policy(&[]);
        let authorized = policy
            .authorize_request(ModelRequest::text_only(
                vec![ChatMessage::public_system("system", "public instructions")],
                ResponseFormatSpec::None,
            ))
            .unwrap();
        let lineage =
            project_model_input_lineage(&authorized.audit, &authorized.input_envelopes).unwrap();
        assert!(is_audited_public_system_prompt(&lineage[0]));
        let mut private = authorized.input_envelopes.clone();
        private[0].sensitivity = Sensitivity::Sensitive;
        let private_lineage = project_model_input_lineage(&authorized.audit, &private).unwrap();
        assert!(!private_lineage[0].public_system_prompt);
        let mut changed = lineage.clone();
        changed[0].source_tool_name = "system_read_info".into();
        assert!(validate_model_input_lineage(&authorized.audit, &changed).is_err());
        changed = lineage.clone();
        changed[0].source_envelope_ids.push("other-input".into());
        assert!(validate_model_input_lineage(&authorized.audit, &changed).is_err());
        let mut serialized = serde_json::to_value(&lineage[0]).unwrap();
        serialized
            .as_object_mut()
            .unwrap()
            .remove("public_system_prompt");
        assert!(serde_json::from_value::<ModelInputLineage>(serialized).is_err());
    }

    #[test]
    fn evolving_system_catalog_keeps_distinct_sources_across_model_calls() {
        let policy = policy(&[]);
        let user = message(
            "user",
            ChatRole::User,
            "report",
            Some(envelope(
                "original-input",
                "send-message",
                b"report",
                Sensitivity::UserContent,
                vec![destination()],
            )),
        );
        let system = |catalog| ChatMessage::public_system("system-catalog", catalog);
        let first = policy
            .authorize_request(ModelRequest::text_only(
                vec![system("catalog A"), user.clone()],
                ResponseFormatSpec::None,
            ))
            .unwrap();
        let replay = policy
            .authorize_request(ModelRequest::text_only(
                vec![system("catalog A"), user.clone()],
                ResponseFormatSpec::None,
            ))
            .unwrap();
        assert_eq!(first.input_envelopes[0], replay.input_envelopes[0]);
        let first_turn = ModelTurn {
            text: "first report".into(),
            stop_reason: StopReason::EndTurn,
            ..Default::default()
        };
        let first_output = policy
            .derive_model_output_envelope(&first_turn, &first.input_envelopes)
            .unwrap();
        let previous = message(
            "previous",
            ChatRole::Assistant,
            &first_turn.text,
            Some(first_output),
        );
        let second = policy
            .authorize_request(ModelRequest::text_only(
                vec![system("catalog B"), user, previous],
                ResponseFormatSpec::None,
            ))
            .unwrap();
        assert_ne!(
            first.input_envelopes[0].envelope_id,
            second.input_envelopes[0].envelope_id
        );
        assert_ne!(
            first.input_envelopes[0].content_sha256(),
            second.input_envelopes[0].content_sha256()
        );
        let second_turn = ModelTurn {
            text: "first report".into(),
            stop_reason: StopReason::EndTurn,
            ..Default::default()
        };
        let output = policy
            .derive_model_output_envelope(&second_turn, &second.input_envelopes)
            .unwrap();
        assert!(
            !output
                .provenance
                .source_envelope_ids
                .contains(&output.envelope_id)
        );
    }

    #[test]
    fn historical_turn_survives_its_receipt_deadline() {
        let destination = destination();
        let mut expired_answer = envelope(
            "expired-answer-envelope",
            "model-response",
            b"old answer derived from an Office observation",
            Sensitivity::Sensitive,
            vec![destination.clone()],
        );
        expired_answer.retention.expires_at_unix_ms = Some(99);

        let request = ModelRequest::text_only(
            vec![
                ChatMessage::public_system("system", "trusted prompt"),
                message(
                    "prior-user",
                    ChatRole::User,
                    "inspect the old selection",
                    Some(envelope(
                        "prior-user-envelope",
                        "send-message",
                        b"inspect the old selection",
                        Sensitivity::UserContent,
                        vec![destination.clone()],
                    )),
                )
                .with_turn_id("prior-turn"),
                message(
                    "prior-answer",
                    ChatRole::Assistant,
                    "old answer derived from an Office observation",
                    Some(expired_answer),
                )
                .with_turn_id("prior-turn"),
                message(
                    "current-user",
                    ChatRole::User,
                    "inspect the current selection",
                    Some(envelope(
                        "current-user-envelope",
                        "send-message",
                        b"inspect the current selection",
                        Sensitivity::UserContent,
                        vec![destination],
                    )),
                )
                .with_turn_id("current-turn"),
            ],
            ResponseFormatSpec::None,
        );

        let authorized = policy(&["document_inspect_live"])
            .authorize_request(request)
            .unwrap();
        let message_ids = authorized
            .request
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            message_ids,
            vec!["system", "prior-user", "prior-answer", "current-user"]
        );
    }

    #[test]
    fn historical_turn_does_not_require_deadline_headroom() {
        let destination = destination();
        let mut expiring_answer = envelope(
            "expiring-answer-envelope",
            "model-response",
            b"answer whose retention is nearly exhausted",
            Sensitivity::Sensitive,
            vec![destination.clone()],
        );
        expiring_answer.retention.expires_at_unix_ms =
            Some(100_u64.saturating_add(MODEL_CALL_RETENTION_HEADROOM_MS));
        let request = ModelRequest::text_only(
            vec![
                message(
                    "prior-answer",
                    ChatRole::Assistant,
                    "answer whose retention is nearly exhausted",
                    Some(expiring_answer),
                )
                .with_turn_id("prior-turn"),
                message(
                    "current-user",
                    ChatRole::User,
                    "continue without stale context",
                    Some(envelope(
                        "current-user-envelope",
                        "send-message",
                        b"continue without stale context",
                        Sensitivity::UserContent,
                        vec![destination],
                    )),
                )
                .with_turn_id("current-turn"),
            ],
            ResponseFormatSpec::None,
        );

        let authorized = policy(&[]).authorize_request(request).unwrap();
        let message_ids = authorized
            .request
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(message_ids, vec!["prior-answer", "current-user"]);
    }

    #[test]
    fn permission_resume_keeps_authorized_history_with_sufficient_retention() {
        let destination = destination();
        let mut observation = envelope(
            "historical-observation-envelope",
            "browser_snapshot_page",
            b"fresh only for the old turn",
            Sensitivity::Sensitive,
            vec![destination.clone()],
        );
        observation.retention.expires_at_unix_ms = Some(1_000_000);
        let request = ModelRequest::text_only(
            vec![
                message(
                    "historical-tool",
                    ChatRole::Tool,
                    "fresh only for the old turn",
                    Some(observation),
                )
                .with_turn_id("historical-turn"),
                message(
                    "permission-resume",
                    ChatRole::User,
                    "continue from the durable requirement and refresh observations",
                    Some(envelope(
                        "permission-resume-envelope",
                        "permission-decision-resume",
                        b"continue from the durable requirement and refresh observations",
                        Sensitivity::UserContent,
                        vec![destination],
                    )),
                )
                .with_turn_id("current-turn"),
            ],
            ResponseFormatSpec::None,
        );
        let mut resume_policy = policy(&["browser_snapshot_page"]);
        resume_policy.permission_resume = true;

        let authorized = resume_policy.authorize_request(request).unwrap();
        let message_ids = authorized
            .request
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(message_ids, vec!["historical-tool", "permission-resume"]);
    }

    #[test]
    fn permission_resume_omits_only_expired_live_reference_catalog() {
        let destination = destination();
        let mut reusable = envelope(
            "reusable-result-envelope",
            "reusable_provider_result_projection",
            b"bounded stale provider references",
            Sensitivity::Sensitive,
            vec![destination.clone()],
        );
        reusable.retention.expires_at_unix_ms = Some(100);
        let request = ModelRequest::text_only(
            vec![
                message(
                    "reusable-results",
                    ChatRole::System,
                    "bounded stale provider references",
                    Some(reusable),
                ),
                message(
                    "permission-resume",
                    ChatRole::User,
                    "continue from durable state without stale provider references",
                    Some(envelope(
                        "permission-resume-envelope",
                        "permission-decision-resume",
                        b"continue from durable state without stale provider references",
                        Sensitivity::UserContent,
                        vec![destination],
                    )),
                )
                .with_turn_id("current-turn"),
            ],
            ResponseFormatSpec::None,
        );
        let mut resume_policy = policy(&[]);
        resume_policy.permission_resume = true;

        let authorized = resume_policy.authorize_request(request).unwrap();
        let message_ids = authorized
            .request
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(message_ids, vec!["permission-resume"]);
    }

    #[test]
    fn history_follows_model_and_connection_changes_within_the_gateway_family() {
        let destination = destination();
        let mut old_destination = DestinationIdentity::Model {
            connection_id: "oss-ai-gateway:1".into(),
            connection_revision: 7,
            model_id: "old-model".into(),
            profile_revision: 8,
        };
        let request = ModelRequest::text_only(
            vec![
                ChatMessage::public_system("system", "trusted prompt"),
                message(
                    "old-permission-resume",
                    ChatRole::User,
                    "old server control replay",
                    Some(envelope(
                        "old-permission-resume-envelope",
                        "permission-decision-resume",
                        b"old server control replay",
                        Sensitivity::UserContent,
                        vec![old_destination.clone()],
                    )),
                )
                .with_turn_id("old-turn"),
                message(
                    "current-user",
                    ChatRole::User,
                    "continue with the new model",
                    Some(envelope(
                        "current-user-envelope",
                        "send-message",
                        b"continue with the new model",
                        Sensitivity::UserContent,
                        vec![destination],
                    )),
                )
                .with_turn_id("current-turn"),
            ],
            ResponseFormatSpec::None,
        );

        let authorized = policy(&[]).authorize_request(request).unwrap();
        let message_ids = authorized
            .request
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            message_ids,
            vec!["system", "old-permission-resume", "current-user"]
        );

        let labelled_for = |destination: DestinationIdentity| {
            ModelRequest::text_only(
                vec![
                    message(
                        "current-user",
                        ChatRole::User,
                        "continue on the new connection",
                        Some(envelope(
                            "current-user-envelope",
                            "send-message",
                            b"continue on the new connection",
                            Sensitivity::UserContent,
                            vec![destination],
                        )),
                    )
                    .with_turn_id("current-turn"),
                ],
                ResponseFormatSpec::None,
            )
        };
        // A new endpoint or credential, or another connection of the family,
        // keeps the conversation.
        if let DestinationIdentity::Model {
            connection_revision,
            ..
        } = &mut old_destination
        {
            *connection_revision += 1;
        }
        assert!(
            policy(&[])
                .authorize_request(labelled_for(old_destination.clone()))
                .is_ok()
        );
        if let DestinationIdentity::Model { connection_id, .. } = &mut old_destination {
            *connection_id = "oss-ai-gateway:2".into();
        }
        assert!(
            policy(&[])
                .authorize_request(labelled_for(old_destination.clone()))
                .is_ok()
        );
        // Another gateway family stays apart.
        if let DestinationIdentity::Model { connection_id, .. } = &mut old_destination {
            *connection_id = "oss-approval-gateway:1".into();
        }
        assert!(matches!(
            policy(&[]).authorize_request(labelled_for(old_destination)),
            Err(ModelEgressError::ExportNotSelected { .. })
        ));
    }

    #[test]
    fn slow_current_turn_keeps_completed_observations() {
        let destination = destination();
        let mut expired_observation = envelope(
            "expired-current-envelope",
            "document_inspect_live",
            b"current Office observation",
            Sensitivity::Sensitive,
            vec![destination.clone()],
        );
        expired_observation.retention.expires_at_unix_ms = Some(99);
        let request = ModelRequest::text_only(
            vec![
                ChatMessage::public_system("system", "trusted prompt"),
                message(
                    "current-user",
                    ChatRole::User,
                    "inspect the current selection",
                    Some(envelope(
                        "current-user-envelope",
                        "send-message",
                        b"inspect the current selection",
                        Sensitivity::UserContent,
                        vec![destination],
                    )),
                )
                .with_turn_id("current-turn"),
                message(
                    "current-tool",
                    ChatRole::Tool,
                    "current Office observation",
                    Some(expired_observation),
                )
                .with_turn_id("current-turn"),
            ],
            ResponseFormatSpec::None,
        );

        let authorized = policy(&["document_inspect_live"])
            .authorize_request(request)
            .unwrap();
        assert_eq!(authorized.request.messages.len(), 3);
    }

    #[test]
    fn model_output_is_immutable_history_after_input_deadline() {
        let destination = destination();
        let mut input = envelope(
            "dispatch-valid-envelope",
            "send-message",
            b"continue",
            Sensitivity::UserContent,
            vec![destination],
        );
        input.retention.expires_at_unix_ms = Some(150);
        let turn = ModelTurn {
            text: "tool plan".into(),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            ..Default::default()
        };
        let mut completion_policy = policy(&[]);
        completion_policy.now_unix_ms = 151;

        let output = completion_policy
            .derive_model_output_envelope(&turn, &[input])
            .unwrap();
        assert_eq!(output.retention.expires_at_unix_ms, None);
        assert!(matches!(output.content, ContentRef::ImmutableBlob { .. }));
        assert_eq!(
            output.provenance.source_envelope_ids,
            vec!["dispatch-valid-envelope"]
        );
    }

    #[test]
    fn missing_unselected_and_secret_content_fail_before_provider_dial() {
        let missing = ModelRequest::text_only(
            vec![ChatMessage::text("user", ChatRole::User, "bare")],
            ResponseFormatSpec::None,
        );
        assert!(matches!(
            policy(&[]).authorize_request(missing),
            Err(ModelEgressError::MissingEnvelope { .. })
        ));

        let bytes = b"bounded observation";
        let unselected = ModelRequest::text_only(
            vec![message(
                "tool",
                ChatRole::Tool,
                std::str::from_utf8(bytes).unwrap(),
                Some(envelope(
                    "unselected",
                    "desktop_inspect_ui",
                    bytes,
                    Sensitivity::Sensitive,
                    Vec::new(),
                )),
            )],
            ResponseFormatSpec::None,
        );
        assert!(matches!(
            policy(&[]).authorize_request(unselected),
            Err(ModelEgressError::ExportNotSelected { .. })
        ));

        let secret = ModelRequest::text_only(
            vec![message(
                "tool",
                ChatRole::Tool,
                "credential",
                Some(envelope(
                    "secret",
                    "desktop_inspect_ui",
                    b"credential",
                    Sensitivity::Secret,
                    Vec::new(),
                )),
            )],
            ResponseFormatSpec::None,
        );
        assert!(matches!(
            policy(&["desktop_inspect_ui"]).authorize_request(secret),
            Err(ModelEgressError::Sink(
                SinkAuthorizationError::ExportSensitivityExceeded
            ))
        ));
    }

    #[test]
    fn followup_without_read_selection_keeps_receipts_and_answers() {
        let destination = destination();
        let mut prior_call = message(
            "prior-call",
            ChatRole::Assistant,
            "",
            Some(envelope(
                "prior-call-envelope",
                "model-response",
                b"tool call",
                Sensitivity::UserContent,
                vec![destination.clone()],
            )),
        )
        .with_turn_id("prior-turn");
        prior_call.tool_calls = vec![ToolCallRef {
            id: "prior-call-id".into(),
            name: "desktop_inspect_ui".into(),
            arguments_json: "{}".into(),
        }];
        let bytes = message_content_bytes(&prior_call).unwrap();
        prior_call.data_envelope = Some(envelope(
            "prior-call-envelope",
            "model-response",
            &bytes,
            Sensitivity::UserContent,
            vec![destination.clone()],
        ));
        let mut prior_tool = message(
            "prior-tool",
            ChatRole::Tool,
            "sensitive old UI",
            Some(envelope(
                "prior-tool-envelope",
                "desktop_inspect_ui",
                b"sensitive old UI",
                Sensitivity::Sensitive,
                Vec::new(),
            )),
        );
        prior_tool.tool_call_id = Some("prior-call-id".into());
        let prior_answer = message(
            "prior-answer",
            ChatRole::Assistant,
            "derived sensitive answer",
            Some(envelope(
                "prior-answer-envelope",
                "model-response",
                b"derived sensitive answer",
                Sensitivity::Sensitive,
                vec![destination.clone()],
            )),
        )
        .with_turn_id("prior-turn");
        let current = message(
            "current-user",
            ChatRole::User,
            "do not read device context",
            Some(envelope(
                "current-user-envelope",
                "send-message",
                b"do not read device context",
                Sensitivity::UserContent,
                vec![destination],
            )),
        )
        .with_turn_id("current-turn");
        let visible_history = vec![prior_call, prior_tool, prior_answer, current];
        let request = ModelRequest::text_only(visible_history.clone(), ResponseFormatSpec::None);

        let authorized = policy(&[]).authorize_request(request).unwrap();
        assert_eq!(authorized.request.messages.len(), 4);
        assert_eq!(authorized.request.messages[1].text, "sensitive old UI");
        assert_eq!(visible_history.len(), 4);
        // A result detached from its original call is not a new export grant.
        let detached =
            ModelRequest::text_only(vec![visible_history[1].clone()], ResponseFormatSpec::None);
        assert!(matches!(
            policy(&[]).authorize_request(detached),
            Err(ModelEgressError::ExportNotSelected { .. })
        ));
        let mut other_sink = policy(&[]);
        if let DestinationIdentity::Model {
            ref mut profile_revision,
            ..
        } = other_sink.destination
        {
            *profile_revision += 1;
        }
        assert!(
            other_sink
                .retained_history_ids(&visible_history)
                .contains("prior-tool")
        );
        let replay = other_sink
            .authorize_request(ModelRequest::text_only(
                visible_history.clone(),
                ResponseFormatSpec::None,
            ))
            .unwrap();
        assert_eq!(replay.request.messages.len(), visible_history.len());
        assert_eq!(replay.request.messages[1].text, "sensitive old UI");
        // A new endpoint or credential keeps the replay; another gateway
        // family does not.
        if let DestinationIdentity::Model {
            connection_revision,
            ..
        } = &mut other_sink.destination
        {
            *connection_revision += 1;
        }
        assert!(
            other_sink
                .authorize_request(ModelRequest::text_only(
                    visible_history.clone(),
                    ResponseFormatSpec::None,
                ))
                .is_ok()
        );
        if let DestinationIdentity::Model { connection_id, .. } = &mut other_sink.destination {
            *connection_id = "oss-approval-gateway:1".into();
        }
        assert!(
            other_sink
                .authorize_request(ModelRequest::text_only(
                    visible_history,
                    ResponseFormatSpec::None,
                ))
                .is_err()
        );
    }

    #[test]
    fn internal_run_control_result_never_prunes_the_current_followup_turn() {
        let destination = destination();
        let user = message(
            "current-user",
            ChatRole::User,
            "latest correction",
            Some(envelope(
                "current-user-envelope",
                "send-message",
                b"latest correction",
                Sensitivity::UserContent,
                vec![destination.clone()],
            )),
        )
        .with_turn_id("current-turn");
        let mut call =
            ChatMessage::text("status-call", ChatRole::Assistant, "").with_turn_id("current-turn");
        call.tool_calls = vec![ToolCallRef {
            id: "status-call-id".into(),
            name: "plan_update".into(),
            arguments_json: "{}".into(),
        }];
        let call_bytes = message_content_bytes(&call).unwrap();
        call.data_envelope = Some(envelope(
            "status-call-envelope",
            "model-response",
            &call_bytes,
            Sensitivity::UserContent,
            vec![destination.clone()],
        ));
        let mut result_envelope = envelope(
            "composed-result-envelope",
            "plan_update",
            b"status updated",
            Sensitivity::UserContent,
            vec![destination],
        );
        result_envelope.provenance.source_provider_id =
            crate::dynamic_run::RUN_CONTROL_PROVIDER_ID.into();
        let mut result = message(
            "status-result",
            ChatRole::Tool,
            "status updated",
            Some(result_envelope),
        );
        result.tool_call_id = Some("status-call-id".into());

        let authorized = policy(&[])
            .authorize_request(ModelRequest::text_only(
                vec![user, call, result],
                ResponseFormatSpec::None,
            ))
            .unwrap();

        assert_eq!(authorized.request.messages.len(), 3);
        assert_eq!(authorized.request.messages[0].message_id, "current-user");
        assert_eq!(authorized.request.messages[2].message_id, "status-result");
    }

    #[test]
    fn completed_wait_status_uses_exact_call_authority_without_authorizing_other_results() {
        let mut call = ChatMessage::agent_tool_calls(
            "wait-proposal",
            "",
            vec![ToolCallRef {
                id: "wait-id".into(),
                name: "background_wait_task".into(),
                arguments_json: "{}".into(),
            }],
        );
        call.data_envelope = Some(envelope(
            "wait-proposal-envelope",
            "model-response",
            &message_content_bytes(&call).unwrap(),
            Sensitivity::Sensitive,
            vec![destination()],
        ));
        // Native results have not yet received model-export authorization.
        let original = envelope(
            "original",
            "command_run",
            b"native output",
            Sensitivity::Sensitive,
            vec![],
        );
        let text = "background task completed; its original result is recorded in the conversation";
        let mut status = ChatMessage::tool_result("wait-status", "wait-id", text);
        status.data_envelope = crate::model_message_labels::composed_envelope(
            &crate::model_content::ModelContent::server_text(text),
            Some(&original),
            "wait-id",
            crate::model_message_labels::ServerResultSource::WaitForTask,
            false,
        )
        .unwrap();
        let audit = |messages| {
            policy(&[])
                .authorize_request(ModelRequest::text_only(messages, ResponseFormatSpec::None))
        };
        for text in [
            text,
            "background task failed; its original result is recorded in the conversation",
        ] {
            let mut receipt = status.clone();
            receipt.text = text.into();
            receipt.data_envelope = crate::model_message_labels::composed_envelope(
                &crate::model_content::ModelContent::server_text(text),
                Some(&original),
                "wait-id",
                crate::model_message_labels::ServerResultSource::WaitForTask,
                false,
            )
            .unwrap();
            assert!(
                receipt
                    .data_envelope
                    .as_ref()
                    .unwrap()
                    .allowed_destinations
                    .is_empty()
            );
            for resumed in [false, true] {
                let mut current_policy = policy(&[]);
                current_policy.permission_resume = resumed;
                assert!(
                    current_policy
                        .authorize_request(ModelRequest::text_only(
                            vec![call.clone(), receipt.clone()],
                            ResponseFormatSpec::None,
                        ))
                        .is_ok()
                );
            }
        }
        // A mismatched name/id or changed gateway must still fail closed.
        let mut old_label = status.clone();
        old_label
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_tool_name = "wait_for_task_status".into();
        assert!(matches!(
            audit(vec![call.clone(), old_label]),
            Err(ModelEgressError::ExportNotSelected { .. })
        ));
        let mut wrong_call = status.clone();
        wrong_call.tool_call_id = Some("another-call".into());
        assert!(audit(vec![call.clone(), wrong_call]).is_err());
        assert!(audit(vec![status.clone()]).is_err());
        // A new credential keeps the exact call's authority; another
        // gateway family does not.
        let mut new_credential = policy(&[]);
        if let DestinationIdentity::Model {
            connection_revision,
            ..
        } = &mut new_credential.destination
        {
            *connection_revision += 1;
        }
        assert!(
            new_credential
                .authorize_request(ModelRequest::text_only(
                    vec![call.clone(), status.clone()],
                    ResponseFormatSpec::None,
                ))
                .is_ok()
        );
        let mut other_gateway = policy(&[]);
        if let DestinationIdentity::Model { connection_id, .. } = &mut other_gateway.destination {
            *connection_id = "oss-approval-gateway:1".into();
        }
        assert!(
            other_gateway
                .authorize_request(ModelRequest::text_only(
                    vec![call.clone(), status.clone()],
                    ResponseFormatSpec::None,
                ))
                .is_err()
        );
        let mut unrelated = ChatMessage::tool_result("unrelated", "native-call", "native output");
        unrelated.data_envelope = Some(original);
        assert!(matches!(
            audit(vec![call, status, unrelated]),
            Err(ModelEgressError::ExportNotSelected { .. })
        ));
    }

    #[test]
    fn image_is_rejected_without_exact_current_screen_export_contract() {
        let mut image = ChatMessage::text("image", ChatRole::User, "screen")
            .with_image("data:image/png;base64,AA==");
        image.data_envelope = Some(envelope(
            "image-envelope",
            "capture-screen",
            b"screen",
            Sensitivity::Sensitive,
            vec![destination()],
        ));
        let request = ModelRequest::text_only(vec![image], ResponseFormatSpec::None);
        assert_eq!(
            policy(&[]).authorize_request(request).unwrap_err(),
            ModelEgressError::ImageNotSupported
        );
    }

    #[test]
    fn explicitly_selected_current_screen_exports_one_sensitive_image() {
        let mut image = ChatMessage::text("screen-result", ChatRole::Tool, "screen metadata")
            .with_image("data:image/png;base64,AA==");
        let bytes = message_content_bytes(&image).unwrap();
        image.data_envelope = Some(envelope(
            "screen-envelope",
            "desktop_capture_screen",
            &bytes,
            Sensitivity::Sensitive,
            Vec::new(),
        ));
        let request = ModelRequest::text_only(vec![image], ResponseFormatSpec::None);

        let authorized = policy(&["desktop_capture_screen"])
            .authorize_request(request)
            .unwrap();
        assert_eq!(authorized.request.messages.len(), 1);
        assert!(!authorized.request.messages[0].image_data_urls.is_empty());
        assert_eq!(authorized.input_envelopes.len(), 1);
        assert_eq!(
            authorized.input_envelopes[0].sensitivity,
            Sensitivity::Sensitive
        );
        assert_eq!(
            authorized.input_envelopes[0].allowed_destinations,
            vec![destination()]
        );
    }

    #[test]
    fn multimodal_owner_message_with_four_max_images_stays_within_sink_budget_and_registers_owner_text()
     {
        let image = crate::conversation_attachment::upload::format_image_data_url(
            "image/png",
            &vec![7u8; crate::image_input::MAX_IMAGE_DECODED_BYTES],
        );
        let mut user = crate::model_message_labels::model_bound_user_message(
            "m-multi".into(),
            "compare all four".into(),
            destination(),
        )
        .unwrap();
        let base_env = user.data_envelope.clone().unwrap();
        user.set_images(vec![
            image.clone(),
            image.clone(),
            image.clone(),
            image.clone(),
        ]);
        let derived =
            crate::model_message_labels::multimodal_user_message_envelope(&user, &[&base_env])
                .unwrap()
                .unwrap();
        user.set_label(Some(derived.clone()));

        let reg = crate::ai_agent::source_registry::registered_leaf(
            &derived,
            1,
            crate::ai_agent::source_registry::SOURCE_CONTRACT_REVISION,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            reg.contract,
            crate::ai_agent::source_registry::RegisteredSourceContract::OwnerText
        );

        let authorized = policy(&[])
            .authorize_request(ModelRequest::text_only(
                vec![user.clone()],
                ResponseFormatSpec::None,
            ))
            .unwrap();
        assert_eq!(authorized.request.messages[0].image_data_urls.len(), 4);
        assert!(authorized.audit.total_bytes < 1024);

        // Fifth image in one request is rejected.
        user.set_images(vec![image; 5]);
        let fifth_env =
            crate::model_message_labels::multimodal_user_message_envelope(&user, &[&base_env])
                .unwrap()
                .unwrap();
        user.set_label(Some(fifth_env));
        assert!(
            policy(&[])
                .authorize_request(ModelRequest::text_only(
                    vec![user],
                    ResponseFormatSpec::None,
                ))
                .is_err()
        );
    }

    #[test]
    fn derived_sensitive_draft_keeps_provenance_and_cannot_enter_other_sinks() {
        let destination = destination();
        let source_bytes = b"customer account observation";
        let request = ModelRequest::text_only(
            vec![message(
                "tool",
                ChatRole::Tool,
                std::str::from_utf8(source_bytes).unwrap(),
                Some(envelope(
                    "sensitive-source",
                    "desktop_inspect_ui",
                    source_bytes,
                    Sensitivity::Sensitive,
                    Vec::new(),
                )),
            )],
            ResponseFormatSpec::None,
        );
        let policy = policy(&["desktop_inspect_ui"]);
        let authorized = policy.authorize_request(request).unwrap();
        let turn = ModelTurn {
            text: "Draft a lookup query for the observed account".into(),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            ..Default::default()
        };
        let derived = policy
            .derive_model_output_envelope(&turn, &authorized.input_envelopes)
            .unwrap();
        assert_eq!(derived.sensitivity, Sensitivity::Sensitive);
        assert!(
            derived
                .provenance
                .source_envelope_ids
                .iter()
                .any(|id| id == "sensitive-source" || id.starts_with("model-export-"))
        );
        assert_eq!(derived.allowed_destinations, vec![destination]);

        let output = model_turn_content_bytes(&turn).unwrap();
        for sink in [
            DestinationIdentity::WebResearch {
                connector_id: "web".into(),
            },
            DestinationIdentity::EmailAccount {
                account_id: "mail".into(),
            },
            DestinationIdentity::ChatAccount {
                account_id: "chat".into(),
            },
        ] {
            assert!(matches!(
                DefaultSinkAuthorizer.authorize(
                    &sink,
                    &[SinkInput {
                        envelope: &derived,
                        bytes: &output,
                    }],
                    policy.now_unix_ms,
                    MAX_SINK_BYTES,
                ),
                Err(SinkAuthorizationError::DestinationNotAllowed)
            ));
        }
    }

    #[test]
    fn authorization_history_authorizes_post_checkpoint_untrusted_output_against_covered_call() {
        let mut assistant = ChatMessage::agent_tool_calls(
            "covered-call",
            "",
            vec![crate::chat::ToolCallRef {
                id: "call-bg".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        );
        assistant.data_envelope = Some(envelope(
            "call-env",
            "model-response",
            crate::model_egress::message_content_bytes(&assistant)
                .unwrap()
                .as_slice(),
            Sensitivity::UserContent,
            vec![destination()],
        ));
        let mut output = ChatMessage::untrusted_output(
            "late-completion",
            "call-bg",
            "task-1",
            "background result",
        );
        output.data_envelope = Some(envelope(
            "bg-receipt",
            "command_run",
            output.text.as_bytes(),
            Sensitivity::Sensitive,
            vec![],
        ));
        let compacted_req = ModelRequest::text_only(vec![output.clone()], ResponseFormatSpec::None);
        assert!(
            policy(&[])
                .authorize_request(compacted_req.clone())
                .is_err()
        );

        let mut with_history = compacted_req;
        with_history.authorization_history = Some(std::sync::Arc::from(
            vec![assistant, output].into_boxed_slice(),
        ));
        let authorized = policy(&[]).authorize_request(with_history).unwrap();
        assert_eq!(authorized.request.messages.len(), 1);
        assert_eq!(authorized.request.messages[0].message_id, "late-completion");
    }

    #[test]
    fn history_export_ids_checks_only_earlier_and_keeps_first_assistant() {
        let mut first = ChatMessage::agent_tool_calls(
            "a1",
            "",
            vec![crate::chat::ToolCallRef {
                id: "dup".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        );
        first.data_envelope = Some(envelope(
            "env-first",
            "model-response",
            crate::model_egress::message_content_bytes(&first)
                .unwrap()
                .as_slice(),
            Sensitivity::UserContent,
            vec![destination()],
        ));
        let mut second = ChatMessage::agent_tool_calls(
            "a2",
            "",
            vec![crate::chat::ToolCallRef {
                id: "dup".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        );
        let other_dest = DestinationIdentity::Model {
            connection_id: "other-gateway".into(),
            connection_revision: 1,
            model_id: "other".into(),
            profile_revision: 1,
        };
        second.data_envelope = Some(envelope(
            "env-second",
            "model-response",
            crate::model_egress::message_content_bytes(&second)
                .unwrap()
                .as_slice(),
            Sensitivity::UserContent,
            vec![other_dest],
        ));
        let mut out = ChatMessage::tool_result("r1", "dup", "ok");
        out.data_envelope = Some(envelope(
            "env-r1",
            "command_run",
            b"ok",
            Sensitivity::Sensitive,
            vec![],
        ));
        // Result before assistant is never authorized.
        assert!(
            !policy(&[])
                .history_export_ids(&[out.clone(), first.clone()])
                .contains("r1")
        );
        // Result after both assistants uses the first assistant's gateway authority.
        assert!(
            policy(&[])
                .history_export_ids(&[first.clone(), second.clone(), out.clone()])
                .contains("r1")
        );
        // When the first matching assistant lacks an envelope, a later one must not grant export.
        let mut no_env = first;
        no_env.data_envelope = None;
        let mut authorized_second = second;
        authorized_second.data_envelope = Some(envelope(
            "env-second-ok",
            "model-response",
            crate::model_egress::message_content_bytes(&authorized_second)
                .unwrap()
                .as_slice(),
            Sensitivity::UserContent,
            vec![destination()],
        ));
        assert!(
            !policy(&[])
                .history_export_ids(&[no_env, authorized_second, out])
                .contains("r1")
        );
    }

    #[test]
    #[ignore]
    fn long_conversation_perf_smoke_50_vs_500() {
        let build = |turns: usize| {
            let mut msgs = Vec::with_capacity(turns * 2);
            for i in 0..turns {
                let cid = format!("c-{i}");
                let mut a = ChatMessage::agent_tool_calls(
                    format!("a-{i}"),
                    "",
                    vec![crate::chat::ToolCallRef {
                        id: cid.clone(),
                        name: "command_run".into(),
                        arguments_json: "{}".into(),
                    }],
                );
                a.data_envelope = Some(envelope(
                    &format!("ae-{i}"),
                    "model-response",
                    crate::model_egress::message_content_bytes(&a)
                        .unwrap()
                        .as_slice(),
                    Sensitivity::UserContent,
                    vec![destination()],
                ));
                let mut r = ChatMessage::tool_result(format!("r-{i}"), cid, "ok");
                r.data_envelope = Some(envelope(
                    &format!("re-{i}"),
                    "command_run",
                    b"ok",
                    Sensitivity::Sensitive,
                    vec![],
                ));
                msgs.push(a);
                msgs.push(r);
            }
            msgs
        };
        let short = build(25);
        let long = build(250);
        let p = policy(&[]);
        let t0 = std::time::Instant::now();
        let _ = crate::result_model_ids::locators(&short);
        let _ = p.history_export_ids(&short);
        let d_short = t0.elapsed();
        let t1 = std::time::Instant::now();
        let _ = crate::result_model_ids::locators(&long);
        let _ = p.history_export_ids(&long);
        let d_long = t1.elapsed();
        eprintln!("locators+history_export_ids: N=50 {d_short:?}, N=500 {d_long:?}");
    }

    #[test]
    fn retraction_placeholder_validates_registers_public_and_crosses_destinations() {
        use crate::ai_agent::source_registry::{RegisteredSourceContract, source_contract};
        use crate::chat::{MessageSafetyReviewStatus, SafetyRetractionKind};
        use crate::content_safety::{
            build_retracted_placeholder_message, is_safety_retraction_placeholder_envelope,
            is_safety_retraction_placeholder_message, retract_message_in_place,
            retraction_placeholder_text,
        };

        let mut user = ChatMessage::text("u-retract", ChatRole::User, "sensitive prompt");
        user.reasoning = Some("hidden reasoning".into());
        user.image_data_urls
            .push("data:image/png;base64,AA==".into());
        user.owner_input_kind = Some(crate::chat::OwnerInputKind::GoalFollowUp);
        user.final_answer = true;
        user.turn_id = Some("turn-1".into());
        user.review_feedback = Some("private".into());
        retract_message_in_place(&mut user, SafetyRetractionKind::SafetyUnavailable);
        assert_eq!(user.message_id, "u-retract");
        assert_eq!(user.turn_id.as_deref(), Some("turn-1"));
        assert_eq!(
            user.owner_input_kind,
            Some(crate::chat::OwnerInputKind::GoalFollowUp)
        );
        assert!(user.final_answer);
        assert!(user.reasoning.is_none());
        assert!(user.image_data_urls.is_empty());
        assert!(user.review_feedback.is_none());
        assert_eq!(
            user.text,
            retraction_placeholder_text(SafetyRetractionKind::SafetyUnavailable)
        );
        assert!(is_safety_retraction_placeholder_message(&user));
        let env = user.data_envelope.as_ref().unwrap();
        assert!(env.allowed_destinations.is_empty());
        assert!(is_safety_retraction_placeholder_envelope(env));
        assert_eq!(source_contract(env), RegisteredSourceContract::PublicSystem);

        // Allowed across arbitrary model destinations while persisted envelope stays empty.
        let other_dest = DestinationIdentity::Model {
            connection_id: "other-gateway:2".into(),
            connection_revision: 3,
            model_id: "other-model".into(),
            profile_revision: 4,
        };
        let mut other_policy = policy(&[]);
        other_policy.destination = other_dest.clone();
        let authorized = other_policy
            .authorize_request(ModelRequest::text_only(
                vec![user.clone()],
                ResponseFormatSpec::None,
            ))
            .unwrap();
        assert_eq!(
            authorized.input_envelopes[0].allowed_destinations,
            vec![other_dest]
        );
        assert_eq!(
            source_contract(&authorized.input_envelopes[0]),
            RegisteredSourceContract::PublicSystem
        );
        let input_snapshot = authorized.input_snapshot().unwrap();
        let registration =
            crate::ai_agent::source_registry::NativeInputPolicyRegistration::capture(
                &input_snapshot,
                crate::ai_agent::source_registry::SOURCE_CONTRACT_REVISION,
                1,
            )
            .unwrap();
        assert_eq!(
            registration.leaves[0].as_ref().unwrap().contract,
            RegisteredSourceContract::PublicSystem
        );
        assert!(
            authorized.request.messages[0]
                .data_envelope
                .as_ref()
                .unwrap()
                .allowed_destinations
                .is_empty()
        );

        // Tampering fails closed.
        let mut tampered = build_retracted_placeholder_message(
            "a-retract".into(),
            ChatRole::Assistant,
            SafetyRetractionKind::PolicyBlocked,
        );
        tampered.text.push('!');
        assert!(!is_safety_retraction_placeholder_message(&tampered));
        assert!(matches!(
            policy(&[]).authorize_request(ModelRequest::text_only(
                vec![tampered],
                ResponseFormatSpec::None,
            )),
            Err(ModelEgressError::InvalidRetractionPlaceholder { .. })
        ));

        let mut env_tampered = build_retracted_placeholder_message(
            "a-retract-2".into(),
            ChatRole::Assistant,
            SafetyRetractionKind::SafeRedirect,
        );
        env_tampered
            .data_envelope
            .as_mut()
            .unwrap()
            .allowed_destinations
            .push(destination());
        assert!(is_safety_retraction_placeholder_envelope(
            env_tampered.data_envelope.as_ref().unwrap()
        ));
        assert!(!is_safety_retraction_placeholder_message(&env_tampered));
        assert!(matches!(
            policy(&[]).authorize_request(ModelRequest::text_only(
                vec![env_tampered],
                ResponseFormatSpec::None,
            )),
            Err(ModelEgressError::InvalidRetractionPlaceholder { .. })
        ));

        // SafetyUnavailable message with wrong kind text is rejected.
        let mut wrong_kind = user;
        wrong_kind.safety_review_status = Some(MessageSafetyReviewStatus::Retracted(
            SafetyRetractionKind::PolicyBlocked,
        ));
        assert!(!is_safety_retraction_placeholder_message(&wrong_kind));
    }

    #[test]
    fn pending_message_requires_exact_speculative_permit_on_agent_use_case() {
        use crate::chat::MessageSafetyReviewStatus;
        use crate::seam::SpeculativeCurrentInputPermit;

        let mut pending = message(
            "u-pending",
            ChatRole::User,
            "hello",
            Some(envelope(
                "env-pending",
                "user_message",
                b"hello",
                Sensitivity::UserContent,
                vec![destination()],
            )),
        );
        pending.safety_review_status = Some(MessageSafetyReviewStatus::Pending);

        // Missing permit fails closed.
        assert!(matches!(
            policy(&[]).authorize_request(ModelRequest::text_only(
                vec![pending.clone()],
                ResponseFormatSpec::None,
            )),
            Err(ModelEgressError::PendingSafetyReview { message_id }) if message_id == "u-pending"
        ));

        // Wrong message_id permit fails closed.
        let mut wrong_id = ModelRequest::text_only(vec![pending.clone()], ResponseFormatSpec::None);
        wrong_id.speculative_input_permit = Some(SpeculativeCurrentInputPermit {
            message_id: "other-msg".into(),
            input_revision: 1,
            lease_token: "lease-1".into(),
        });
        assert!(matches!(
            policy(&[]).authorize_request(wrong_id),
            Err(ModelEgressError::PendingSafetyReview { .. })
        ));

        // Exact permit on non-Agent use_case fails closed.
        let mut wrong_use_case =
            ModelRequest::text_only(vec![pending.clone()], ResponseFormatSpec::None);
        wrong_use_case.use_case = crate::model_profile::ModelUseCase::ContextCompression;
        wrong_use_case.speculative_input_permit = Some(SpeculativeCurrentInputPermit {
            message_id: "u-pending".into(),
            input_revision: 1,
            lease_token: "lease-1".into(),
        });
        assert!(matches!(
            policy(&[]).authorize_request(wrong_use_case),
            Err(ModelEgressError::PendingSafetyReview { .. })
        ));

        // Exact permit on Agent use_case passes.
        let mut allowed = ModelRequest::text_only(vec![pending], ResponseFormatSpec::None);
        allowed.use_case = crate::model_profile::ModelUseCase::Agent;
        allowed.speculative_input_permit = Some(SpeculativeCurrentInputPermit {
            message_id: "u-pending".into(),
            input_revision: 1,
            lease_token: "lease-1".into(),
        });
        assert!(policy(&[]).authorize_request(allowed).is_ok());
    }
}
