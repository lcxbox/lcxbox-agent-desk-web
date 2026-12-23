//! Authorize original bytes, persist typed bodies, then publish bounded references.
use super::{batch::*, source::*, *};
use crate::{
    chat::ChatMessage,
    seam::{ModelRequest, SessionSeam, ToolOutputFormat},
    session::PersistedAgentSession,
};
use desk_agent_protocol::{
    AgentError, OperationOutput, ReadContextOutput,
    data_lineage::{ContentRef, DataEnvelope},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawSlot {
    pub path: String,
    pub attachment_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawResult {
    /// Content key for comparing distinct fully externalized results.
    pub original_sha256: String,
    pub original_envelope: Option<DataEnvelope>,
    pub restorable: bool,
    /// None means the entire original text/JSON is in one attachment.
    pub template: Option<Value>,
    pub slots: Vec<RawSlot>,
    pub envelope: Option<DataEnvelope>,
}

/// Correlate a durable completion with its original receipt after externalization.
/// The receipt label identifies the receipt; the externalized body is in trusted
/// storage. This is only an identity check; action authorization still needs
/// live sources.
pub fn matches_original(
    message: &ChatMessage,
    text: &str,
    envelope: Option<&DataEnvelope>,
) -> bool {
    if let Some(raw) = &message.raw_result {
        raw.original_envelope.as_ref() == envelope && raw.original_sha256 == digest(text.as_bytes())
    } else {
        message.text == text && message.data_envelope.as_ref() == envelope
    }
}

pub fn failed_delivery(
    mut original: ChatMessage,
    error: &AgentError,
) -> Result<ChatMessage, AgentError> {
    let proof = RawResult {
        original_sha256: digest(original.text.as_bytes()),
        original_envelope: original.data_envelope.clone(),
        restorable: false,
        template: None,
        slots: vec![],
        envelope: None,
    };
    let content = crate::model_input::describe_error("result_delivery", &error.message);
    let label = projection_envelope(
        original.data_envelope.as_ref(),
        content.as_bytes(),
        "delivery-error",
        &original.message_id,
    )?;
    original.replace_content(content, label);
    original.raw_result = Some(Box::new(proof));
    original.resolved_result = None;
    Ok(original)
}

/// Derive bytes without broadening authority. The caller must first verify and
/// authorize the original result, including its complete byte charge.
/// `object_id` names the message or attachment that carries the projected bytes;
/// each object is projected at most once per purpose, which keeps labels in one
/// request distinct.
pub fn projection_envelope(
    parent: Option<&DataEnvelope>,
    bytes: &[u8],
    purpose: &str,
    object_id: &str,
) -> Result<Option<DataEnvelope>, AgentError> {
    let Some(parent) = parent else {
        return Ok(None);
    };
    parent
        .validate()
        .map_err(|_| invalid("Invalid original result label"))?;
    let mut envelope = parent.clone();
    envelope.envelope_id = format!("attachment-{purpose}-{object_id}");
    envelope.content = ContentRef::Projection {
        projection: format!("attachment-{purpose}"),
        size_bytes: bytes.len() as u64,
        media_type: "application/octet-stream".into(),
    };
    envelope.provenance.source_envelope_ids = vec![parent.envelope_id.clone()];
    envelope
        .validate()
        .map_err(|_| invalid("Invalid attachment projection label"))?;
    Ok(Some(envelope))
}

struct Prepared {
    delivery: PreparedDelivery,
    template: Option<Value>,
    paths: Vec<String>,
    command: Option<desk_agent_protocol::ExecOutput>,
}

fn prepare(
    identity: &DeliveryIdentity<'_>,
    text: &str,
    format: ToolOutputFormat,
    now: u64,
) -> Result<Prepared, AgentError> {
    let mut template = None;
    let mut paths = vec![];
    let mut parts = vec![];
    let mut command = None;
    let mut field =
        |value: &Value, path: String, name: String, truncated: bool| -> Result<(), AgentError> {
            let body = value
                .pointer(&path)
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("Typed result body is missing"))?;
            parts.push(OutputPart {
                name,
                content: PartContent::Text(body.into()),
                source_truncated: truncated,
            });
            paths.push(path);
            Ok(())
        };
    match format {
        ToolOutputFormat::Text => parts.push(OutputPart {
            name: "result".into(),
            content: PartContent::Text(text.into()),
            source_truncated: false,
        }),
        ToolOutputFormat::Json => parts.push(OutputPart {
            name: "result".into(),
            content: PartContent::Json(text.into()),
            source_truncated: false,
        }),
        ToolOutputFormat::WebDocument => {
            let value: Value =
                serde_json::from_str(text).map_err(|_| invalid("Invalid web document result"))?;
            let truncated = value["truncated"].as_bool().unwrap_or(false);
            field(&value, "/excerpt".into(), "body".into(), truncated)?;
            template = Some(value);
        }
        ToolOutputFormat::Operation => {
            let output = serde_json::from_str::<OperationOutput>(text)
                .map_err(|_| invalid("Invalid typed operation result"))?;
            match source_format(&output) {
                SourceFormat::Json
                    if matches!(
                        &output,
                        OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(_))
                    ) =>
                {
                    // UI observations stay in the message. Only the final tree uses the model budget.
                    validate_json_size(&output, text.len())?;
                }
                SourceFormat::Json => {
                    parts.push(OutputPart {
                        name: "result".into(),
                        content: PartContent::Json(text.into()),
                        source_truncated: serde_json::to_value(&output)
                            .ok()
                            .and_then(|value| {
                                value
                                    .get("ReadContext")?
                                    .as_object()?
                                    .values()
                                    .next()?
                                    .get("truncated")?
                                    .as_bool()
                            })
                            .unwrap_or(false),
                    });
                }
                SourceFormat::Image => {
                    return Err(invalid("Image output must use the reviewed image path"));
                }
                SourceFormat::FileText => {
                    let value = serde_json::to_value(&output)
                        .map_err(|_| invalid("Cannot encode file result"))?;
                    field(
                        &value,
                        "/ReadContext/FileContentRead/content_utf8".into(),
                        "body".into(),
                        false,
                    )?;
                    template = Some(value);
                }
                SourceFormat::TerminalText => {
                    let OperationOutput::ReadContext(ReadContextOutput::TerminalOutputInspect(
                        ref terminal,
                    )) = output
                    else {
                        unreachable!()
                    };
                    let value = serde_json::to_value(&output)
                        .map_err(|_| invalid("Cannot encode terminal result"))?;
                    for (index, entry) in terminal.entries.iter().enumerate() {
                        field(
                            &value,
                            format!("/ReadContext/TerminalOutputInspect/entries/{index}/content"),
                            format!("terminal_{index}"),
                            entry.truncated,
                        )?;
                    }
                    template = Some(value);
                }
                SourceFormat::Command => {
                    let OperationOutput::Exec(ref exec) = output else {
                        unreachable!()
                    };
                    command = Some(exec.clone());
                    let value = serde_json::to_value(&output)
                        .map_err(|_| invalid("Cannot encode command result"))?;
                    use desk_agent_protocol::ExecOutputStreams;
                    match &exec.streams {
                        ExecOutputStreams::Split {
                            stdout_truncated,
                            stderr_truncated,
                            ..
                        } => {
                            field(
                                &value,
                                "/Exec/streams/stdout".into(),
                                "stdout".into(),
                                *stdout_truncated,
                            )?;
                            field(
                                &value,
                                "/Exec/streams/stderr".into(),
                                "stderr".into(),
                                *stderr_truncated,
                            )?;
                        }
                        ExecOutputStreams::PtyCombined { truncated, .. } => field(
                            &value,
                            "/Exec/streams/terminal".into(),
                            "terminal".into(),
                            *truncated,
                        )?,
                    }
                    template = Some(value);
                }
            }
        }
    }
    let mut force_external = vec![false; parts.len()];
    let mut delivery = prepare_delivery_with_forced(identity, parts.clone(), &force_external, now)?;
    if !delivery.attachments.is_empty()
        && let Some(base_template) = &template
    {
        loop {
            let mut candidate = base_template.clone();
            for (index, part) in delivery.parts.iter().enumerate() {
                if matches!(part.content, DeliveredContent::Attachment { .. })
                    && let Some(path) = paths.get(index)
                    && let Some(slot) = candidate.pointer_mut(path)
                {
                    *slot = Value::Null;
                }
            }
            if candidate.to_string().len() <= MAX_JSON_BYTES {
                break;
            }
            let next_inline = delivery
                .parts
                .iter()
                .enumerate()
                .filter_map(|(index, part)| {
                    if force_external[index] {
                        return None;
                    }
                    match &part.content {
                        DeliveredContent::Inline {
                            kind: ContentKind::Text,
                            text,
                        } => Some((index, text.len())),
                        _ => None,
                    }
                })
                .max_by_key(|(_, len)| *len)
                .map(|(index, _)| index);
            let Some(index) = next_inline else {
                break;
            };
            force_external[index] = true;
            delivery = prepare_delivery_with_forced(identity, parts.clone(), &force_external, now)?;
        }
    }
    Ok(Prepared {
        delivery,
        template,
        paths,
        command,
    })
}

fn identity<'a>(
    session: &'a PersistedAgentSession,
    message: &'a ChatMessage,
) -> Result<DeliveryIdentity<'a>, AgentError> {
    Ok(DeliveryIdentity {
        conversation_id: &session.conversation_id,
        actor_id: &session.actor_id,
        device_id: &session.device_id,
        message_id: &message.message_id,
        tool_call_id: message
            .tool_call_id
            .as_deref()
            .ok_or_else(|| invalid("Tool result has no call identity"))?,
    })
}

/// Simulate reference alias assignment with the real session history order so
/// inline fitting measures the exact JSON size that will be delivered to the model.
#[inline(never)]
fn preview_observed_references(
    session: &PersistedAgentSession,
    message: &ChatMessage,
) -> Result<crate::ui_references::UiReferenceState, AgentError> {
    let mut history = Vec::with_capacity(session.conversation.len() + 1);
    if let Some(pos) = session
        .conversation
        .iter()
        .position(|m| m.message_id == message.message_id && m.tool_call_id == message.tool_call_id)
    {
        history.extend_from_slice(&session.conversation[..pos]);
    } else {
        history.extend_from_slice(&session.conversation);
    }
    history.push(message.clone());
    let mut refs = session.ui_references.clone();
    refs.observe_file_history(&history, &session.file_scope)?;
    if session.agent_role.subagent().is_some() {
        refs.observe_evidence(&history)?;
    }
    refs.observe(&history)?;
    Ok(refs)
}

/// Validate the projected size only for tools that deliver JSON to the model.
/// With `INLINE_JSON_BYTES == MAX_JSON_BYTES`, valid JSON no longer splits into
/// attachment storage, while projections that add fields must still respect the limit.
#[inline(never)]
fn validate_projected_json_budget(
    session: &PersistedAgentSession,
    message: &ChatMessage,
) -> Result<(), AgentError> {
    let preview_refs = preview_observed_references(session, message)?;
    let mut projected = message.clone();
    crate::ui_model_ids::project_result_view(&mut projected, Some(&preview_refs), None);
    crate::ui_model_ids::project_call_facts(&mut projected);
    if projected.text == message.text {
        return Ok(());
    }
    prepare_text(ContentKind::Json, projected.text).map_err(|error| AgentError {
        kind: AgentErrorKind::OutputLimitExceeded,
        message: error.message,
        retryable: false,
        safe_for_model: true,
        error_code: None,
    })?;
    Ok(())
}

/// Whether delivery stores any part of this tool result as an attachment.
pub fn stores_body(
    session: &PersistedAgentSession,
    message: &ChatMessage,
    format: ToolOutputFormat,
) -> Result<bool, AgentError> {
    let prepared = prepare(&identity(session, message)?, &message.text, format, 0)?;
    Ok(!prepared.delivery.attachments.is_empty())
}

pub async fn externalize(
    store: &dyn SessionSeam,
    session: &PersistedAgentSession,
    message: ChatMessage,
    format: ToolOutputFormat,
    policy: Option<&crate::model_egress::ModelEgressPolicy>,
    now: Result<u64, AgentError>,
) -> Result<ChatMessage, AgentError> {
    externalize_with(store, session, message, format, policy, now, &[]).await
}

#[allow(clippy::too_many_arguments)]
pub async fn externalize_with(
    store: &dyn SessionSeam,
    session: &PersistedAgentSession,
    mut message: ChatMessage,
    format: ToolOutputFormat,
    policy: Option<&crate::model_egress::ModelEgressPolicy>,
    now: Result<u64, AgentError>,
    extra: &[PreparedAttachment],
) -> Result<ChatMessage, AgentError> {
    if session.device_id.is_empty() && !session.has_admitted_personal_input() {
        return Err(invalid(
            "Attachment delivery has no admitted personal conversation",
        ));
    }
    let identity = identity(session, &message)?;
    let prepared = prepare(&identity, &message.text, format, 0)?;
    if prepared.delivery.parts.iter().any(|part| {
        matches!(
            part.content,
            DeliveredContent::Inline {
                kind: ContentKind::Json,
                ..
            }
        )
    }) {
        validate_projected_json_budget(session, &message)?;
    }
    if prepared.delivery.attachments.is_empty() {
        if !extra.is_empty() {
            store.store_attachment_batch(session, extra).await?;
        }
        return Ok(message);
    }
    // The stored reference is never used as a substitute for original-byte authorization.
    let (source, attachment_parent) = if let Some(policy) = policy {
        let mut history = session.conversation.clone();
        history.push(message.clone());
        let mut authorized = policy
            .authorize_request_with_history(
                ModelRequest::text_only(
                    vec![message.clone()],
                    crate::prompt::ResponseFormatSpec::None,
                ),
                &history,
            )
            .map_err(|error| error.agent_error())?;
        // `request` keeps source labels. A later attachment read has no originating
        // call to re-derive authority from, so it needs the admitted export label.
        let exported = authorized.input_envelopes.pop();
        (authorized.request.messages.remove(0), exported)
    } else {
        (message.clone(), message.data_envelope.clone())
    };
    let now = now?;
    let mut delivery = prepared.delivery;
    for part in &mut delivery.attachments {
        part.metadata.created_at_unix_ms = now;
        part.metadata.last_accessed_at_unix_ms = now;
        part.metadata.source_envelope = projection_envelope(
            attachment_parent.as_ref(),
            &part.content,
            &part.metadata.part,
            &part.metadata.attachment_id,
        )?;
    }
    let canonical = prepared
        .template
        .as_ref()
        .map(Value::to_string)
        .unwrap_or_else(|| source.text.clone());
    let mut raw = RawResult {
        original_sha256: digest(message.text.as_bytes()),
        original_envelope: message.data_envelope.clone(),
        restorable: !delivery
            .attachments
            .iter()
            .any(|part| part.metadata.storage_truncated),
        template: prepared.template.clone(),
        slots: vec![],
        envelope: if prepared.template.is_some() {
            projection_envelope(
                source.data_envelope.as_ref(),
                canonical.as_bytes(),
                "raw",
                &message.message_id,
            )?
        } else {
            source.data_envelope.clone()
        },
    };
    for (index, part) in delivery.parts.iter().enumerate() {
        if let DeliveredContent::Attachment { reference } = &part.content {
            let path = prepared.paths.get(index).cloned().unwrap_or_default();
            if let Some(template) = &mut raw.template {
                *template
                    .pointer_mut(&path)
                    .ok_or_else(|| invalid("Invalid raw result slot"))? = Value::Null;
            }
            raw.slots.push(RawSlot {
                path,
                attachment_id: reference.attachment_id.clone(),
            });
        }
    }
    if raw
        .template
        .as_ref()
        .is_some_and(|value| value.to_string().len() > MAX_JSON_BYTES)
    {
        return Err(AgentError {
            kind: AgentErrorKind::OutputLimitExceeded,
            message: "Tool result metadata exceeds 32768 bytes; narrow the source query. The operation must not be repeated.".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        });
    }
    let content = if let Some(exec) = prepared.command {
        json!({"started":exec.started,"exit_code":exec.exit_code,"termination_signal":exec.termination_signal,"failure":exec.failure,"diagnostics":exec.diagnostics,"duration_ms":exec.duration_ms,"redactions_applied":!exec.redactions.is_empty(),"streams":delivery.parts,
            "read_with": READ_ATTACHMENT_TOOL}).to_string()
    } else {
        let mut value = json!({"result_externalized":true,"parts":delivery.parts,"read_with":READ_ATTACHMENT_TOOL,
            "notice":"Read via read_conversation_attachment before acting; do not repeat this action."});
        if let Some(tool) = source
            .data_envelope
            .as_ref()
            .map(|e| &e.provenance.source_tool_name)
        {
            value["tool"] = json!(tool);
        }
        // Only carry a bounded status declared by the source, never infer success.
        if let Ok(original) = serde_json::from_str::<Value>(&source.text)
            && let Some(status) = original
                .get("result")
                .filter(|status| status.to_string().len() <= 256)
        {
            value["result"] = status.clone();
        }
        value.to_string()
    };
    let mut batch = delivery.attachments.clone();
    batch.extend_from_slice(extra);
    store.store_attachment_batch(session, &batch).await?;
    let label = projection_envelope(
        source.data_envelope.as_ref(),
        content.as_bytes(),
        "reference",
        &message.message_id,
    )?;
    message.replace_content(content, label);
    // A truncated text prefix cannot be a trusted full result for later actions.
    if !delivery
        .attachments
        .iter()
        .any(|part| part.metadata.storage_truncated)
    {
        let mut resolved = source;
        resolved.replace_content(canonical, raw.envelope.clone());
        message.resolved_result = Some(Box::new(resolved));
    }
    message.raw_result = Some(Box::new(raw));
    Ok(message)
}

/// Internal validation never consumes content or updates attachment access time.
/// Missing content removes operation authority, but leaves the historical reference.
pub async fn resolve_session(
    store: &dyn SessionSeam,
    session: &mut PersistedAgentSession,
) -> Result<(), AgentError> {
    let subject = session.clone();
    resolve_with(session, |id| {
        let subject = &subject;
        async move { store.read_attachment(subject, &id, false).await }
    })
    .await
}

/// Runtime adapters can resolve under an already held transaction/owner fence.
pub async fn resolve_with<F, Fut>(
    session: &mut PersistedAgentSession,
    mut read: F,
) -> Result<(), AgentError>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<PreparedAttachment, AgentError>>,
{
    for index in 0..session.conversation.len() {
        let Some(raw) = session.conversation[index].raw_result.clone() else {
            continue;
        };
        session.conversation[index].resolved_result = None;
        if !raw.restorable {
            continue;
        }
        let mut template = raw.template.clone();
        let mut whole = None;
        let mut missing = false;
        for slot in &raw.slots {
            let part = match read(slot.attachment_id.clone()).await {
                Ok(part) => part,
                Err(_) => {
                    missing = true;
                    break;
                }
            };
            if part.metadata.message_id != session.conversation[index].message_id {
                return Err(invalid("Raw result attachment binding changed"));
            }
            part.metadata.verify(&part.content)?;
            let text = String::from_utf8(part.content)
                .map_err(|_| invalid("Invalid raw result encoding"))?;
            if let Some(template) = &mut template {
                *template
                    .pointer_mut(&slot.path)
                    .ok_or_else(|| invalid("Invalid raw result slot"))? = Value::String(text);
            } else {
                whole = Some(text);
            }
        }
        if missing {
            continue;
        }
        let text = template
            .map(|value| value.to_string())
            .or(whole)
            .ok_or_else(|| invalid("Raw result body missing"))?;
        if raw
            .envelope
            .as_ref()
            .is_some_and(|envelope| envelope.content.size_bytes() != text.len() as u64)
        {
            return Err(invalid(
                "Raw result reconstruction does not match its label",
            ));
        }
        let mut resolved = session.conversation[index].clone();
        resolved.replace_content(text, raw.envelope);
        resolved.raw_result = None;
        resolved.resolved_result = None;
        session.conversation[index].resolved_result = Some(Box::new(resolved));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    #[derive(Default)]
    pub(crate) struct Store(RefCell<Vec<PreparedAttachment>>);
    #[async_trait::async_trait(?Send)]
    impl SessionSeam for Store {
        async fn claim_turn(
            &self,
            _: crate::seam::ClaimTurnParams,
        ) -> Result<PersistedAgentSession, crate::seam::ClaimError> {
            unreachable!()
        }
        async fn save(&self, _: &mut PersistedAgentSession) -> Result<(), AgentError> {
            Ok(())
        }
        async fn store_attachment_batch(
            &self,
            _: &PersistedAgentSession,
            parts: &[PreparedAttachment],
        ) -> Result<Vec<AttachmentMetadata>, AgentError> {
            self.0.borrow_mut().extend_from_slice(parts);
            Ok(parts.iter().map(|part| part.metadata.clone()).collect())
        }
        async fn read_attachment(
            &self,
            _: &PersistedAgentSession,
            id: &str,
            consume: bool,
        ) -> Result<PreparedAttachment, AgentError> {
            assert!(!consume, "internal resolution must not touch LRU");
            self.0
                .borrow()
                .iter()
                .find(|part| part.metadata.attachment_id == id)
                .cloned()
                .ok_or_else(|| invalid("evicted"))
        }
    }
    fn session() -> PersistedAgentSession {
        PersistedAgentSession::new(
            "run",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "now",
        )
    }
    fn gateway() -> desk_agent_protocol::data_lineage::DestinationIdentity {
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        }
    }

    fn tool_label() -> DataEnvelope {
        use desk_agent_protocol::data_lineage::{
            DATA_ENVELOPE_SCHEMA_VERSION, DataProvenance, RetentionBoundary, Sensitivity,
        };
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "tool-result".into(),
            content: ContentRef::Message {
                message_id: "tool-message".into(),
                size_bytes: 8,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "desktop.ui".into(),
                source_tool_name: crate::tool_names::INSPECT_DESKTOP_UI.into(),
                source_object_id: Some("call".into()),
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: vec![gateway()],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        }
    }

    #[test]
    fn projections_are_named_by_their_carrier_without_a_digest() {
        let destination = gateway();
        let parent = tool_label();
        let first = projection_envelope(Some(&parent), b"same", "reference", "message-1")
            .unwrap()
            .unwrap();
        let second = projection_envelope(Some(&parent), b"same", "reference", "message-2")
            .unwrap()
            .unwrap();
        assert_eq!(first.envelope_id, "attachment-reference-message-1");
        assert!(
            matches!(&first.content, ContentRef::Projection { projection, size_bytes, .. }
            if projection == "attachment-reference" && *size_bytes == 4)
        );
        assert_eq!(first.content_sha256(), None);
        assert_eq!(first.provenance.source_envelope_ids, vec!["tool-result"]);
        // Equal bytes projected for two carriers stay distinct within one request.
        crate::sink_authorizer::authorize_model_history(
            &destination,
            &[
                crate::sink_authorizer::SinkInput {
                    envelope: &first,
                    bytes: b"same",
                },
                crate::sink_authorizer::SinkInput {
                    envelope: &second,
                    bytes: b"same",
                },
            ],
            1,
            crate::sink_authorizer::MAX_SINK_BYTES,
        )
        .unwrap();
        assert_eq!(
            projection_envelope(None, b"same", "reference", "message-1").unwrap(),
            None
        );
    }
    #[tokio::test]
    async fn attachment_keeps_the_gateway_authority_admitted_when_it_was_stored() {
        use crate::model_egress::ModelEgressPolicy;
        use desk_agent_protocol::data_lineage::{
            ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance,
            DestinationIdentity, RetentionBoundary, Sensitivity,
        };
        let store = Store::default();
        let session = session();
        let original = json!({"body": "data".repeat(9000)}).to_string();
        let sha = digest(original.as_bytes());
        // A device read result carries no destination until it is admitted for a model.
        let mut result = ChatMessage::tool_result("message", "call", &original);
        result.data_envelope = Some(DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "tool-result".into(),
            content: ContentRef::ImmutableBlob {
                blob_id: "tool-result".into(),
                sha256: sha.clone(),
                size_bytes: original.len() as u64,
                media_type: "application/octet-stream".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "desktop.ui".into(),
                source_tool_name: crate::tool_names::INSPECT_DESKTOP_UI.into(),
                source_object_id: Some("call".into()),
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: Vec::new(),
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        });
        let gateway = |revision| DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: revision,
            model_id: "model".into(),
            profile_revision: 1,
        };
        let policy = |destination| ModelEgressPolicy {
            destination,
            selected_source_tools: [crate::tool_names::INSPECT_DESKTOP_UI.to_string()].into(),
            export_authorization_id: "selection".into(),
            now_unix_ms: 100,
            byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
            permission_resume: false,
        };
        externalize(
            &store,
            &session,
            result,
            ToolOutputFormat::Text,
            Some(&policy(gateway(1))),
            Ok(1),
        )
        .await
        .unwrap();
        let stored = store.0.borrow();
        let envelope = stored[0].metadata.source_envelope.as_ref().unwrap();
        assert!(policy(gateway(1)).has_gateway_authority(envelope));
        // A new endpoint or credential keeps the attachment; another gateway
        // family does not.
        assert!(policy(gateway(2)).has_gateway_authority(envelope));
        assert!(
            !policy(DestinationIdentity::Model {
                connection_id: "approval:1".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            })
            .has_gateway_authority(envelope)
        );
    }

    #[tokio::test]
    async fn delivered_attachments_reach_the_model_and_read_by_alias() {
        let store = Store::default();
        let mut session = session();
        let original = json!({"body": "data".repeat(9000)}).to_string();
        let message = externalize(
            &store,
            &session,
            ChatMessage::tool_result("message", "call", &original),
            ToolOutputFormat::Text,
            None,
            Ok(1),
        )
        .await
        .unwrap();
        let native = message.raw_result.as_ref().unwrap().slots[0]
            .attachment_id
            .clone();
        assert!(message.text.contains(&native));
        session.conversation.push(message);
        assert!(
            session
                .ui_references
                .observe(&session.conversation)
                .unwrap()
        );
        let mut projected = session.conversation[0].clone();
        crate::ui_model_ids::project_model_message(
            &mut projected,
            Some(&session.ui_references),
            &[],
            crate::model_profile::ModelUseCase::Agent,
        );
        assert!(projected.text.contains(r#""attachment_id":"att1""#));
        assert!(!projected.text.contains(&native));

        let call = crate::chat::ToolCall {
            id: "read".into(),
            name: READ_ATTACHMENT_TOOL.into(),
            arguments_json: json!({"attachment_id": "att1"}).to_string(),
        };
        let resolved =
            crate::ui_model_ids::resolve_session_call_with_context(&call, &session, 1, None)
                .unwrap();
        let input: super::super::model_read::Input =
            serde_json::from_str(&resolved.arguments_json).unwrap();
        assert_eq!(input.attachment_id, native);
        let part = store
            .read_attachment(&session, &input.attachment_id, false)
            .await
            .unwrap();
        let (page, _) = super::super::model_read::text_page_with_references(
            &part,
            &input,
            "read",
            100000,
            None,
            &crate::model_observability::tool::ToolObservation::default(),
            &crate::redaction::CustomRules::none(),
            &Default::default(),
            &mut session.ui_references,
        )
        .unwrap();
        assert!(page.contains(r#""attachment_id":"att1""#));
        assert!(!page.contains(&native));
    }

    #[test]
    fn screenshot_bodies_split_only_when_delivery_stores_them() {
        let session = session();
        let json = |bytes: usize| json!({"body": "x".repeat(bytes)}).to_string();
        for (text, format, stored) in [
            (json(6 * 1024), ToolOutputFormat::Json, false),
            (json(20 * 1024), ToolOutputFormat::Json, false),
            ("x".repeat(20 * 1024), ToolOutputFormat::Text, false),
            ("x".repeat(36 * 1024), ToolOutputFormat::Text, true),
        ] {
            let message = ChatMessage::tool_result("message", "call", &text);
            assert_eq!(
                super::stores_body(&session, &message, format).unwrap(),
                stored,
                "{format:?} {}",
                text.len()
            );
        }
        let oversized_json = ChatMessage::tool_result("message", "call", json(36 * 1024));
        assert_eq!(
            super::stores_body(&session, &oversized_json, ToolOutputFormat::Json)
                .unwrap_err()
                .kind,
            AgentErrorKind::OutputLimitExceeded
        );
    }

    #[tokio::test]
    async fn json_is_externalized_without_preview_and_restored_only_for_internal_checks() {
        let store = Store::default();
        let mut session = session();
        let original =
            json!({"parent_window_id":"private-id", "body":"data".repeat(9000)}).to_string();
        let message = externalize(
            &store,
            &session,
            ChatMessage::tool_result("message", "call", &original),
            ToolOutputFormat::Text,
            None,
            Ok(1),
        )
        .await
        .unwrap();
        assert_eq!(
            externalize(
                &Store::default(),
                &session,
                ChatMessage::tool_result("message-ov", "call-ov", &original),
                ToolOutputFormat::Json,
                None,
                Ok(1),
            )
            .await
            .unwrap_err()
            .kind,
            AgentErrorKind::OutputLimitExceeded
        );
        assert!(matches_original(&message, &original, None));
        // The receipt label identifies the original result.
        assert!(!matches_original(&message, &original, Some(&tool_label())));
        assert!(!message.text.contains("private-id"));
        assert!(message.text.contains(READ_ATTACHMENT_TOOL));
        assert_eq!(message.trusted_tool_result().text, original);
        session.conversation.push(message);
        let encoded = session.encode_json_for_storage().unwrap();
        assert!(!encoded.contains("private-id"));
        let mut restored = PersistedAgentSession::decode_json(&encoded).unwrap();
        resolve_session(&store, &mut restored).await.unwrap();
        assert_eq!(
            restored.conversation[0].trusted_tool_result().text,
            original
        );
        // A reconstruction must match the size its label declares.
        let mut mislabelled = restored.clone();
        mislabelled.conversation[0]
            .raw_result
            .as_mut()
            .unwrap()
            .envelope = Some(tool_label());
        assert!(resolve_session(&store, &mut mislabelled).await.is_err());
        store.0.borrow_mut().clear();
        resolve_session(&store, &mut restored).await.unwrap();
        assert!(
            !restored.conversation[0]
                .trusted_tool_result()
                .text
                .contains("private-id")
        );
        assert!(restored.conversation[0].text.contains(READ_ATTACHMENT_TOOL));
    }
    #[tokio::test]
    async fn split_command_streams_stay_text_and_reconstruct_typed_original() {
        let store = Store::default();
        let mut session = session();
        let command = OperationOutput::Exec(desk_agent_protocol::ExecOutput {
            started: true,
            termination_signal: None,
            failure: None,
            diagnostics: vec![],
            exit_code: Some(19),
            duration_ms: 80,
            redactions: vec![],
            streams: desk_agent_protocol::ExecOutputStreams::Split {
                stdout: "{JSON-looking text}\n".repeat(2000),
                stderr: "small error".into(),
                stdout_truncated: true,
                stderr_truncated: false,
                stdout_total_bytes: 0,
                stderr_total_bytes: 0,
            },
            file_changes: None,
        });
        let original = serde_json::to_string(&command).unwrap();
        let message = externalize(
            &store,
            &session,
            ChatMessage::tool_result("message", "call", original),
            ToolOutputFormat::Operation,
            None,
            Ok(1),
        )
        .await
        .unwrap();
        let body: Value = serde_json::from_str(&message.text).unwrap();
        assert_eq!(body["exit_code"], 19);
        assert_eq!(body["streams"][0]["content"]["storage"], "attachment");
        assert_eq!(body["streams"][1]["content"]["storage"], "inline");
        assert_eq!(store.0.borrow()[0].metadata.kind, ContentKind::Text);
        session.conversation.push(message);
        let mut restored =
            PersistedAgentSession::decode_json(&session.encode_json_for_storage().unwrap())
                .unwrap();
        resolve_session(&store, &mut restored).await.unwrap();
        assert_eq!(
            serde_json::from_str::<OperationOutput>(
                &restored.conversation[0].trusted_tool_result().text
            )
            .unwrap(),
            command
        );
    }
    #[tokio::test]
    async fn oversized_json_never_creates_an_attachment() {
        let store = Store::default();
        let error = externalize(
            &store,
            &session(),
            ChatMessage::tool_result(
                "message",
                "call",
                json!({"body":"x".repeat(MAX_JSON_BYTES)}).to_string(),
            ),
            ToolOutputFormat::Json,
            None,
            Ok(1),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.kind,
            desk_agent_protocol::AgentErrorKind::OutputLimitExceeded
        );
        assert!(store.0.borrow().is_empty());
    }

    #[tokio::test]
    async fn forty_kib_file_content_read_externalizes_without_json_32kib_error() {
        use desk_agent_protocol::computer_use::{FileContentReadOutput, ObjectKind, ObjectRef};
        let store = Store::default();
        let mut sess = session();
        let body = "0123456789abcdef0123456789abcdef\n".repeat(1250);
        assert!(body.len() > MAX_JSON_BYTES);
        let read_out = OperationOutput::ReadContext(ReadContextOutput::FileContentRead(
            FileContentReadOutput {
                segments: vec![],
                file: ObjectRef {
                    token: "file-tok".into(),
                    snapshot_id: "snap-1".into(),
                    object_kind: ObjectKind::File,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                },
                display_name: "README.md".into(),
                relative_path: Some("README.md".into()),
                content_utf8: body.clone(),
                byte_len: body.len() as u64,
                sha256: "a".repeat(64),
                total_lines: 1250,
                start_line: 1,
                end_line: 1250,
                truncated: false,
                next_start_byte: None,
                matches: vec![],
            },
        ));
        let raw = serde_json::to_string(&read_out).unwrap();
        let msg = externalize(
            &store,
            &sess,
            ChatMessage::tool_result("msg-big-read", "call-big-read", raw),
            ToolOutputFormat::Operation,
            None,
            Ok(1),
        )
        .await
        .unwrap();
        assert_eq!(store.0.borrow().len(), 1);
        assert_eq!(store.0.borrow()[0].metadata.kind, ContentKind::Text);
        assert_eq!(store.0.borrow()[0].content.as_slice(), body.as_bytes());
        let reference: Value = serde_json::from_str(&msg.text).unwrap();
        assert_eq!(reference["result_externalized"], true);
        assert_eq!(reference["read_with"], READ_ATTACHMENT_TOOL);
        sess.conversation.push(msg);
        let mut restored =
            PersistedAgentSession::decode_json(&sess.encode_json_for_storage().unwrap()).unwrap();
        resolve_session(&store, &mut restored).await.unwrap();
        assert_eq!(
            serde_json::from_str::<OperationOutput>(
                &restored.conversation[0].trusted_tool_result().text
            )
            .unwrap(),
            read_out
        );
    }

    #[tokio::test]
    async fn projected_small_json_inspect_stays_inline_without_attachment() {
        use desk_agent_protocol::computer_use::{
            DirectoryEntryProjection, FileMetadataInspectOutput, FileMetadataProjection,
            ObjectKind, ObjectRef,
        };
        use desk_agent_protocol::data_lineage::{
            ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataProvenance, RetentionBoundary,
            Sensitivity,
        };
        let store = Store::default();
        let sess = session();
        let make_ref = |idx: usize| ObjectRef {
            token: format!("token-{idx:04}-{}", "0".repeat(24)),
            snapshot_id: "file-selection-snapshot-0001".into(),
            object_kind: ObjectKind::File,
            expires_at: "2099-01-01T00:00:00Z".into(),
        };
        let make_inspect = |count: usize| {
            let directory_entries = (0..count)
                .map(|idx| DirectoryEntryProjection {
                    display_name: format!("entry_{idx:03}.rs"),
                    exact_name: None,
                    relative_path: Some(format!("src/entry_{idx:03}.rs")),
                    is_directory: false,
                    byte_len: Some(128 + idx as u64),
                    modified_at: Some("2026-12-10T00:00:00Z".into()),
                    object_ref: Some(make_ref(idx)),
                    parent_snapshot_id: "file-selection-parent-snapshot-0001".into(),
                })
                .collect();
            OperationOutput::ReadContext(ReadContextOutput::FileMetadataInspect(
                FileMetadataInspectOutput {
                    snapshot_id: "file-selection-root".into(),
                    entries: vec![FileMetadataProjection {
                        object_ref: make_ref(9999),
                        display_name: "workspace".into(),
                        is_directory: true,
                        byte_len: None,
                        modified_at: None,
                    }],
                    directory_entries,
                    truncated: false,
                    pagination_id: None,
                    pagination_consistency: None,
                    next_cursor: None,
                },
            ))
        };
        let inline_raw = serde_json::to_string(&make_inspect(64)).unwrap();
        assert!(
            inline_raw.len() <= INLINE_JSON_BYTES && inline_raw.len() <= MAX_JSON_BYTES,
            "raw len={}",
            inline_raw.len()
        );
        let mut msg = ChatMessage::tool_result("msg-inspect", "call-inspect", &inline_raw);
        msg.set_label(Some(DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "env-inspect".into(),
            content: ContentRef::ImmutableBlob {
                blob_id: "blob-inspect".into(),
                sha256: "a".repeat(64),
                size_bytes: inline_raw.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: crate::tool_names::INSPECT_FILES.into(),
                source_tool_name: crate::tool_names::INSPECT_FILES.into(),
                source_object_id: None,
                source_envelope_ids: vec![],
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: vec![],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        }));
        assert!(!super::stores_body(&sess, &msg, ToolOutputFormat::Operation).unwrap());
        let delivered = externalize(&store, &sess, msg, ToolOutputFormat::Operation, None, Ok(1))
            .await
            .unwrap();
        assert!(store.0.borrow().is_empty());
        assert!(delivered.raw_result.is_none());
        assert_eq!(delivered.text, inline_raw);

        // Above 32 KiB raw JSON still fails even if projection would shrink it.
        let oversized_raw = serde_json::to_string(&make_inspect(140)).unwrap();
        assert!(oversized_raw.len() > MAX_JSON_BYTES);
        let mut oversized_msg = ChatMessage::tool_result("msg-over", "call-over", &oversized_raw);
        oversized_msg.set_label(delivered.data_envelope.clone());
        let err = externalize(
            &store,
            &sess,
            oversized_msg,
            ToolOutputFormat::Operation,
            None,
            Ok(1),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.kind,
            desk_agent_protocol::AgentErrorKind::OutputLimitExceeded
        );
    }

    #[tokio::test]
    async fn desktop_ui_typed_results_stay_inline_up_to_the_full_observation_limit() {
        use desk_agent_protocol::computer_use::{
            ComputerUseAdapterKind, ComputerUseAdapterRef, ObjectKind, ObjectRef, UiInspectOutput,
            UiLocationStatus, UiNodeLocation, UiNodeProjection,
        };
        let store = Store::default();
        let mut sess = session();
        sess.conversation.push(ChatMessage::agent_tool_calls(
            "assistant-1",
            "",
            vec![crate::chat::ToolCallRef {
                id: "call-1".into(),
                name: crate::tool_names::INSPECT_DESKTOP_UI.into(),
                arguments_json: "{}".into(),
            }],
        ));
        let window_ref = ObjectRef {
            token: format!("win-{}", "a".repeat(56)),
            snapshot_id: "snap-ui-0001".into(),
            object_kind: ObjectKind::Window,
            expires_at: "2099-01-01T00:00:00Z".into(),
        };
        let make_ui = |count: usize, extra_name_len: usize| {
            let nodes = (0..count)
                .map(|i| UiNodeProjection {
                    location: UiNodeLocation {
                        status: UiLocationStatus::Available,
                        window: Some(window_ref.clone()),
                        bounds: None,
                    },
                    application_state: None,
                    element_id: Some(format!("ax-elem-{i:04}-{}", "b".repeat(48))),
                    collapsed_children: 0,
                    ancestor_path: vec![],
                    native_id: None,
                    object_ref: ObjectRef {
                        token: format!("ax-elem-{i:04}-{}", "b".repeat(48)),
                        snapshot_id: "snap-ui-0001".into(),
                        object_kind: ObjectKind::UiElement,
                        expires_at: "2099-01-01T00:00:00Z".into(),
                    },
                    parent_index: (i > 0).then_some(0),
                    role: "AXButton".into(),
                    name: Some(format!("Btn{i}_{}", "x".repeat(extra_name_len))),
                    value: None,
                    is_protected: false,
                    enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
                    focused: None,
                    selected: None,
                    text_selection: None,
                    editable: None,
                    toggle_state: None,
                    range: None,
                    expansion: None,
                    supported_actions: vec![],
                })
                .collect();
            serde_json::to_string(&OperationOutput::ReadContext(
                ReadContextOutput::DesktopUiInspect(UiInspectOutput {
                    retirements: vec![],
                    application_token: None,
                    wait: None,
                    snapshot_id: "snap-ui-0001".into(),
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::MacosAccessibility,
                        version: "test".into(),
                    },
                    nodes,
                    application_state: None,
                    focus_node: None,
                    context_ancestors: Vec::new(),
                    context_edges: Vec::new(),
                    owner_selectable_windows: vec![],
                    truncated: false,
                }),
            ))
            .unwrap()
        };

        let fit_raw = make_ui(120, 4);
        assert!(fit_raw.len() > MAX_JSON_BYTES && fit_raw.len() < MAX_UI_JSON_BYTES);
        let fit_msg = ChatMessage::tool_result("msg-fit", "call-1", &fit_raw);
        let refs_before = sess.ui_references.clone();
        assert!(!super::stores_body(&sess, &fit_msg, ToolOutputFormat::Operation).unwrap());
        assert_eq!(sess.ui_references, refs_before);
        let delivered = externalize(
            &store,
            &sess,
            fit_msg,
            ToolOutputFormat::Operation,
            None,
            Ok(1),
        )
        .await
        .unwrap();
        assert!(store.0.borrow().is_empty());
        assert_eq!(delivered.text, fit_raw);

        // The same bytes without a typed operation contract have the ordinary JSON limit.
        let generic = ChatMessage::tool_result("generic", "call-1", &fit_raw);
        assert!(stores_body(&sess, &generic, ToolOutputFormat::Json).is_err());
        for bytes in [
            MAX_UI_JSON_BYTES - 1,
            MAX_UI_JSON_BYTES,
            MAX_UI_JSON_BYTES + 1,
        ] {
            let raw = make_ui(1, bytes - make_ui(1, 0).len());
            assert_eq!(raw.len(), bytes);
            let output: OperationOutput = serde_json::from_str(&raw).unwrap();
            let expected = bytes <= MAX_UI_JSON_BYTES;
            assert_eq!(validate_output(&output).is_ok(), expected);
            let msg = ChatMessage::tool_result("msg-huge", "call-1", &raw);
            let delivered =
                externalize(&store, &sess, msg, ToolOutputFormat::Operation, None, Ok(1)).await;
            if expected {
                let delivered = delivered.unwrap();
                assert_eq!(delivered.text, raw);
                assert!(delivered.raw_result.is_none());
            } else {
                assert_eq!(
                    delivered.unwrap_err().kind,
                    desk_agent_protocol::AgentErrorKind::OutputLimitExceeded
                );
            }
        }
        assert!(store.0.borrow().is_empty());
    }

    #[tokio::test]
    async fn mixed_command_streams_escalate_inline_part_to_keep_template_bounded() {
        use desk_agent_protocol::{ExecOutput, ExecOutputStreams};
        let store = Store::default();
        let sess = session();
        let exec = ExecOutput {
            started: true,
            exit_code: Some(0),
            termination_signal: None,
            failure: None,
            diagnostics: vec![],
            duration_ms: 12,
            redactions: vec![],
            file_changes: None,
            streams: ExecOutputStreams::Split {
                stdout: "o".repeat(40 * 1024),
                stdout_total_bytes: (40 * 1024) as u64,
                stdout_truncated: false,
                stderr: "e".repeat(32 * 1024),
                stderr_total_bytes: (32 * 1024) as u64,
                stderr_truncated: false,
            },
        };
        let raw_text = serde_json::to_string(&OperationOutput::Exec(exec)).unwrap();
        let msg = ChatMessage::tool_result("msg-exec-mix", "call-exec-mix", &raw_text);
        let delivered = externalize(&store, &sess, msg, ToolOutputFormat::Operation, None, Ok(1))
            .await
            .unwrap();
        let raw = delivered.raw_result.expect("externalized command receipt");
        assert!(raw.template.unwrap().to_string().len() <= MAX_JSON_BYTES);
        assert_eq!(raw.slots.len(), 2);
        assert_eq!(store.0.borrow().len(), 2);
    }

    #[tokio::test]
    async fn json_escaping_and_metadata_overflow_return_output_limit_exceeded() {
        use desk_agent_protocol::{
            ExecOutput, ExecOutputStreams,
            native_diagnostic::{DiagnosticStage, NativeDiagnostic},
        };
        let store = Store::default();
        let sess = session();
        let exec = ExecOutput {
            started: true,
            exit_code: Some(0),
            termination_signal: None,
            failure: None,
            diagnostics: vec![],
            duration_ms: 12,
            redactions: vec![],
            file_changes: None,
            streams: ExecOutputStreams::Split {
                stdout: "o".repeat(40 * 1024),
                stdout_total_bytes: (40 * 1024) as u64,
                stdout_truncated: false,
                stderr: "\"".repeat(24 * 1024),
                stderr_total_bytes: (24 * 1024) as u64,
                stderr_truncated: false,
            },
        };
        let raw_text = serde_json::to_string(&OperationOutput::Exec(exec)).unwrap();
        let msg = ChatMessage::tool_result("msg-exec-esc", "call-exec-esc", &raw_text);
        let delivered = externalize(&store, &sess, msg, ToolOutputFormat::Operation, None, Ok(1))
            .await
            .unwrap();
        let raw = delivered.raw_result.expect("escalated stderr receipt");
        assert!(raw.template.unwrap().to_string().len() <= MAX_JSON_BYTES);
        assert_eq!(raw.slots.len(), 2);

        let huge_meta = ExecOutput {
            started: true,
            exit_code: Some(0),
            termination_signal: None,
            failure: None,
            diagnostics: (0..40)
                .map(|i| {
                    NativeDiagnostic::new(
                        DiagnosticStage::OutputRead,
                        &format!("op-{i}"),
                        "test",
                        Some(i),
                        &"d".repeat(1000),
                    )
                })
                .collect(),
            duration_ms: 12,
            redactions: vec![],
            file_changes: None,
            streams: ExecOutputStreams::Split {
                stdout: "o".repeat(40 * 1024),
                stdout_total_bytes: (40 * 1024) as u64,
                stdout_truncated: false,
                stderr: String::new(),
                stderr_total_bytes: 0,
                stderr_truncated: false,
            },
        };
        let meta_text = serde_json::to_string(&OperationOutput::Exec(huge_meta)).unwrap();
        let meta_msg = ChatMessage::tool_result("msg-exec-meta", "call-exec-meta", &meta_text);
        let err = externalize(
            &store,
            &sess,
            meta_msg,
            ToolOutputFormat::Operation,
            None,
            Ok(1),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, AgentErrorKind::OutputLimitExceeded);
    }

    #[test]
    fn projected_json_expansion_above_32k_is_rejected_with_output_limit_exceeded() {
        let sess = session();
        let oversized = ChatMessage::tool_result(
            "m-ov",
            "c-ov",
            format!("{{\"x\":\"{}\"}}", "a".repeat(MAX_JSON_BYTES)),
        );
        let err = match prepare(
            &identity(&sess, &oversized).unwrap(),
            &oversized.text,
            ToolOutputFormat::Json,
            0,
        ) {
            Ok(_) => panic!("expected OutputLimitExceeded"),
            Err(err) => err,
        };
        assert_eq!(err.kind, AgentErrorKind::OutputLimitExceeded);

        // Verify raw JSON <= 32 KiB that expands above 32 KiB under projection (host_call on Failed)
        // returns OutputLimitExceeded.
        use desk_agent_protocol::data_lineage::{
            ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataProvenance, RetentionBoundary,
            Sensitivity,
        };
        let raw_payload = format!("{{\"x\":\"{}\"}}", "a".repeat(MAX_JSON_BYTES - 8));
        assert!(raw_payload.len() <= MAX_JSON_BYTES);
        let mut exact_msg = ChatMessage::tool_result("m-exact", "c-exact", &raw_payload);
        exact_msg.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Failed);
        exact_msg.set_label(Some(DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "env-exact".into(),
            content: ContentRef::ImmutableBlob {
                blob_id: "blob-exact".into(),
                sha256: "a".repeat(64),
                size_bytes: raw_payload.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "test".into(),
                source_tool_name: "test".into(),
                source_object_id: None,
                source_envelope_ids: vec![],
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: vec![],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        }));
        let err = validate_projected_json_budget(&sess, &exact_msg);
        assert_eq!(err.unwrap_err().kind, AgentErrorKind::OutputLimitExceeded);
    }
}
