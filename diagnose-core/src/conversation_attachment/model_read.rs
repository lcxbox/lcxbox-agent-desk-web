//! Model reads retain their body until accepted and safe to release.
use super::{ContentKind, MAX_PAGE_BYTES, batch::PreparedAttachment, invalid, read::*};
use crate::chat::ChatMessage;
use desk_agent_protocol::AgentError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub attachment_id: String,
    pub cursor: Option<String>,
    pub query: Option<String>,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    #[serde(default = "default_true")]
    pub regex: bool,
    #[serde(default = "default_true")]
    pub case_sensitive: bool,
    #[serde(default)]
    pub context_lines: usize,
    pub max_bytes: Option<usize>,
}

fn default_true() -> bool {
    true
}

impl Input {
    pub fn request(&self) -> Result<ReadRequest, AgentError> {
        if self.attachment_id.is_empty()
            || self.attachment_id.len() > 256
            || self.context_lines > 10
            || self
                .query
                .as_ref()
                .is_some_and(|q| !crate::search_matcher::valid_query(q, 1024))
            || (self.query.is_some() && (self.start_line.is_some() || self.end_line.is_some()))
            || (self.query.is_none()
                && (!self.case_sensitive || !self.regex || self.context_lines != 0))
        {
            return Err(invalid(
                "Invalid attachment selection; search and line ranges cannot be combined",
            ));
        }
        Ok(ReadRequest {
            attachment_id: self.attachment_id.clone(),
            selection: match &self.query {
                Some(query) => ReadMode::Pattern {
                    query: query.clone(),
                    regex: self.regex,
                    case_sensitive: self.case_sensitive,
                    context_lines: self.context_lines,
                },
                None => ReadMode::Read {
                    start_line: self.start_line,
                    end_line: self.end_line,
                },
            },
            max_bytes: self.max_bytes.unwrap_or(MAX_PAGE_BYTES),
            limit: 1000,
            cursor: self.cursor.clone(),
        })
    }

    pub fn validate_image(&self) -> Result<(), AgentError> {
        self.request()?;
        if self.cursor.is_some()
            || self.query.is_some()
            || self.start_line.is_some()
            || self.end_line.is_some()
        {
            // max_bytes bounds text pages only. Argument preparation fills its schema
            // default, so its presence never means the model asked to page an image.
            return Err(invalid(
                "Images do not support text search, line ranges or paging",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadReceipt {
    pub input: Input,
    pub projection_version: u32,
    pub body_bytes: usize,
    pub original_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
    pub consumed: bool,
    pub released: bool,
}

#[cfg(test)]
/// Includes JSON escaping and protocol message framing, not just raw page bytes.
pub fn text_page(
    part: &PreparedAttachment,
    input: &Input,
    call_id: &str,
    budget: usize,
    observation: &crate::model_observability::tool::ToolObservation,
) -> Result<(String, ReadReceipt), AgentError> {
    let custom = crate::redaction::CustomRules::none();
    let known = Default::default();
    text_page_impl(
        part,
        input,
        call_id,
        budget,
        None,
        observation,
        &custom,
        &known,
        None,
    )
}

/// `framed_limit` bounds the encoded tool response, including JSON escaping
/// and protocol framing, when the turn shares a response byte budget.
#[allow(clippy::too_many_arguments)]
pub(crate) fn text_page_with_references(
    part: &PreparedAttachment,
    input: &Input,
    call_id: &str,
    budget: usize,
    framed_limit: Option<u32>,
    observation: &crate::model_observability::tool::ToolObservation,
    custom_redaction: &crate::redaction::CustomRules,
    known_secrets: &crate::redaction::KnownSecrets,
    references: &mut crate::ui_references::UiReferenceState,
) -> Result<(String, ReadReceipt), AgentError> {
    text_page_impl(
        part,
        input,
        call_id,
        budget,
        framed_limit,
        observation,
        custom_redaction,
        known_secrets,
        Some(references),
    )
}

#[allow(clippy::too_many_arguments)]
fn text_page_impl(
    part: &PreparedAttachment,
    input: &Input,
    call_id: &str,
    budget: usize,
    framed_limit: Option<u32>,
    observation: &crate::model_observability::tool::ToolObservation,
    custom_redaction: &crate::redaction::CustomRules,
    known_secrets: &crate::redaction::KnownSecrets,
    mut references: Option<&mut crate::ui_references::UiReferenceState>,
) -> Result<(String, ReadReceipt), AgentError> {
    if part.metadata.kind == ContentKind::Image {
        return Err(invalid("Use the image read path"));
    }
    let request = input.request()?;
    super::read::verify_observed(&part.metadata, &part.content, observation)?;
    let mut projected = project_json_part(part, references.as_deref())?;
    // Credentials (owner secrets, built-in rules, and platform custom rules)
    // are hidden in the whole view before search, line split, and paging so
    // secrets crossing page boundaries are recognized before truncation/slicing.
    let view = std::str::from_utf8(&projected.as_ref().unwrap_or(part).content)
        .map_err(|_| invalid("Invalid attachment encoding"))?;
    if let std::borrow::Cow::Owned(redacted) =
        crate::redaction::redact_model_egress(view, custom_redaction, known_secrets)
    {
        let mut derived = projected.take().unwrap_or_else(|| part.clone());
        derived.content = redacted.into_bytes();
        derived.metadata.size_bytes = derived.content.len() as u64;
        derived.metadata.source_envelope = None;
        projected = Some(derived);
    }
    let page_part = projected.as_ref().unwrap_or(part);
    let mut upper = request.max_bytes;
    let render = super::read::prepare_page(
        &page_part.metadata,
        &page_part.content,
        &request,
        observation,
    )?;
    // Reduce only the new read; never discard an earlier read to make it fit.
    loop {
        let mut page = render(upper)?;
        let native_cursor = page.cursor.clone();
        if let Some(references) = references.as_deref() {
            if let Some(cursor) = native_cursor.as_deref() {
                page.cursor = Some(references.attachment_cursor_alias(cursor)?);
            }
            if let Some(alias) = references.attachment_alias(&page.attachment_id) {
                page.attachment_id = alias.into();
            }
        }
        let content =
            serde_json::to_string(&page).map_err(|_| invalid("Cannot encode attachment page"))?;
        let framed_fits = match framed_limit {
            Some(maximum) => {
                crate::ai_agent::history::serialized_tool_response_bytes(call_id, &content, None)
                    .map_err(invalid)?
                    <= maximum
            }
            None => true,
        };
        if framed_fits
            && crate::trim::model_context_cost(&ChatMessage::tool_result(
                "attachment-page",
                call_id,
                &content,
            )) <= budget
        {
            if let (Some(references), Some(cursor)) =
                (references.as_deref_mut(), native_cursor.as_deref())
            {
                let registered = references.register_attachment_cursor(
                    &part.metadata.attachment_id,
                    &part.metadata.message_id,
                    cursor,
                )?;
                if page.cursor.as_deref() != Some(registered.as_str()) {
                    return Err(invalid("Attachment cursor changed before page commit"));
                }
            }
            let mut selected = input.clone();
            selected.max_bytes = Some(upper);
            return Ok((
                content.clone(),
                ReadReceipt {
                    input: selected,
                    projection_version: if projected.is_some() { 2 } else { 1 },
                    body_bytes: page.body_bytes,
                    original_envelope: None,
                    consumed: false,
                    released: false,
                },
            ));
        }
        if upper <= 4 {
            return Err(invalid(
                "Insufficient model context for this attachment page; complete or compress the current turn before reading more",
            ));
        }
        upper = (upper / 2).max(4);
    }
}

/// Model paging uses the same reducing view as inline results. Source proof and
/// storage remain bound to the original bytes, not the derived page representation.
fn project_json_part(
    part: &PreparedAttachment,
    references: Option<&crate::ui_references::UiReferenceState>,
) -> Result<Option<PreparedAttachment>, AgentError> {
    if part.metadata.kind != ContentKind::Json {
        return Ok(None);
    }
    let Some(source) = &part.metadata.source_envelope else {
        return Ok(None);
    };
    let call_id = part
        .metadata
        .source
        .tool_call_id()
        .ok_or_else(|| invalid("JSON attachment requires a tool_call_id source"))?;
    let mut message = ChatMessage::tool_result(
        &part.metadata.message_id,
        call_id,
        std::str::from_utf8(&part.content)
            .map_err(|_| invalid("Invalid JSON attachment encoding"))?,
    );
    message.set_label(Some(source.clone()));
    crate::ui_model_ids::project_result_view(&mut message, references, None);
    if message.text.as_bytes() == part.content.as_slice() {
        return Ok(None);
    }
    let mut projected = part.clone();
    projected.content = message.text.into_bytes();
    projected.metadata.size_bytes = projected.content.len() as u64;
    // This is a derived local view. The receipt retains the original source
    // proof; its signed label must never be relabelled as the projected bytes.
    projected.metadata.source_envelope = None;
    Ok(Some(projected))
}

fn receipt_content(receipt: &ReadReceipt) -> String {
    serde_json::json!({"attachment_read": {
            "attachment_id": receipt.input.attachment_id,
            "selection": receipt.input,
            "body_bytes": receipt.body_bytes,
            "notice": "This page was read earlier and its body was released. Read it again if needed. An evicted attachment or exhausted read budget prevents rereading."
        }}).to_string()
}

/// Stable identity for summary proofs across consumption and body release.
/// It binds the attachment, selection and body size, not the rendered page
/// body: the page comes from the same immutable attachment in trusted storage.
pub fn canonical_source(message: &ChatMessage) -> Result<ChatMessage, AgentError> {
    let Some(receipt) = &message.attachment_read else {
        return Ok(message.clone());
    };
    if receipt.released && message.text != receipt_content(receipt) {
        return Err(invalid("Attachment read proof does not match its body"));
    }
    let mut canonical = message.clone();
    canonical.replace_content(receipt_content(receipt), receipt.original_envelope.clone());
    let record = canonical.attachment_read.as_mut().unwrap();
    record.consumed = false;
    record.released = false;
    Ok(canonical)
}

/// Unfinished reads cannot silently reuse a cached body after attachment eviction.
/// Internal verification does not count as user/model access for LRU purposes.
pub async fn validate_pending_reads(
    store: &dyn crate::seam::SessionSeam,
    session: &crate::session::PersistedAgentSession,
) -> Result<(), AgentError> {
    for message in &session.conversation {
        let Some(receipt) = &message.attachment_read else {
            continue;
        };
        canonical_source(message)?;
        if receipt.released {
            continue;
        }
        let part = store
            .read_attachment(session, &receipt.input.attachment_id, false)
            .await?;
        part.metadata.verify(&part.content)?;
        if !matches!(receipt.projection_version, 1 | 2) {
            return Err(invalid(
                "Attachment source or page representation changed; the unfinished read cannot be replayed",
            ));
        }
    }
    Ok(())
}

pub fn mark_consumed(messages: &mut [ChatMessage], sent_ids: &std::collections::HashSet<String>) {
    for message in messages {
        if sent_ids.contains(&message.message_id)
            && let Some(receipt) = &mut message.attachment_read
        {
            receipt.consumed = true;
        }
    }
}

/// The model-visible page `text` read for call `call_id`: the attachment's
/// own text, labelled under the attachment's label.
pub fn page_message(
    call_id: &str,
    text: String,
    attachment: &desk_agent_protocol::data_lineage::DataEnvelope,
) -> Result<ChatMessage, AgentError> {
    ChatMessage::tool_result_from(
        "attachment-page",
        call_id,
        &crate::model_content::ModelContent::builder()
            .sourced(&crate::model_content::Sourced::new(
                text,
                attachment.clone(),
            ))
            .build(),
        Some(attachment),
        crate::model_message_labels::ServerResultSource::ReadAttachmentPage,
    )
}

/// Release complete groups atomically. A protected member keeps every sibling intact.
pub fn release_consumed(
    messages: &mut [ChatMessage],
    protection: &crate::model_context::ContextProtectionSet,
) -> Result<usize, AgentError> {
    release_consumed_from(messages, protection, 0)
}

/// As [`release_consumed`], limited to the groups starting at `first`, which
/// must be a group boundary. Earlier messages are left untouched.
pub fn release_consumed_from(
    messages: &mut [ChatMessage],
    protection: &crate::model_context::ContextProtectionSet,
    first: usize,
) -> Result<usize, AgentError> {
    let mut replacements = Vec::new();
    let mut start = first;
    while start < messages.len() {
        let head = &messages[start];
        let end = if head.role == crate::chat::ChatRole::Assistant && !head.tool_calls.is_empty() {
            crate::model_context::tool_group_end(messages, start)
        } else {
            start + 1
        };
        if !protection.protects_group(&messages[start..end]) {
            for (offset, message) in messages[start..end].iter().enumerate() {
                let Some(receipt) = message
                    .attachment_read
                    .as_ref()
                    .filter(|r| r.consumed && !r.released)
                else {
                    continue;
                };
                let index = start + offset;
                let mut replacement = crate::model_message_labels::rewritten_result(
                    messages,
                    index,
                    message
                        .tool_call_id
                        .as_deref()
                        .unwrap_or(&message.message_id),
                    &crate::model_content::ModelContent::server_text(receipt_content(receipt)),
                    crate::model_message_labels::ServerResultSource::AttachmentReadReceipt,
                )?;
                replacement.attachment_read.as_mut().unwrap().released = true;
                replacement.prepared_context_cost.0 = None;
                replacements.push((index, replacement));
            }
        }
        start = end;
    }
    let count = replacements.len();
    for (index, message) in replacements {
        messages[index] = message;
    }
    Ok(count)
}

/// Settles every unreleased attachment read receipt within the covered range
/// `[covered_from, covered_through]` when a checkpoint commits, so later
/// attachment eviction cannot strand the session. Because [`canonical_source`]
/// already normalizes both released and unreleased receipts to the same
/// canonical stub, `covered_projection_sha256` remains unchanged.
pub(crate) fn settle_covered(
    messages: &mut [ChatMessage],
    covered_from: &str,
    covered_through: &str,
) -> Result<usize, AgentError> {
    let Some(from) = messages.iter().position(|m| m.message_id == covered_from) else {
        return Ok(0);
    };
    let Some(through) = messages
        .iter()
        .position(|m| m.message_id == covered_through)
    else {
        return Ok(0);
    };
    if through < from {
        return Ok(0);
    }
    let mut replacements = Vec::new();
    for index in from..=through {
        let message = &messages[index];
        let Some(receipt) = message.attachment_read.as_ref().filter(|r| !r.released) else {
            continue;
        };
        let mut replacement = crate::model_message_labels::rewritten_result(
            messages,
            index,
            message
                .tool_call_id
                .as_deref()
                .unwrap_or(&message.message_id),
            &crate::model_content::ModelContent::server_text(receipt_content(receipt)),
            crate::model_message_labels::ServerResultSource::AttachmentReadReceipt,
        )?;
        let record = replacement.attachment_read.as_mut().unwrap();
        record.consumed = true;
        record.released = true;
        replacement.prepared_context_cost.0 = None;
        replacements.push((index, replacement));
    }
    let count = replacements.len();
    for (index, message) in replacements {
        messages[index] = message;
    }
    Ok(count)
}

pub fn release_session_reads(
    session: &mut crate::session::PersistedAgentSession,
    protection: &crate::model_context::ContextProtectionSet,
) -> Result<usize, AgentError> {
    if !session.conversation.iter().any(|m| {
        m.attachment_read
            .as_ref()
            .is_some_and(|r| r.consumed && !r.released)
    }) || crate::thinking_context::thinking_chain_blocks_release(session, protection, None)
    {
        return Ok(0);
    }
    release_consumed(&mut session.conversation, protection)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_registers_under_the_attachment_it_was_read_from() {
        use crate::ai_agent::source_registry::{
            NativeInputPolicyRegistration, RegisteredSourceContract, SOURCE_CONTRACT_REVISION,
        };
        let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        };
        let attachment = crate::model_message_labels::model_bound_user_message(
            "attachment".into(),
            "Quarterly notes".into(),
            destination.clone(),
        )
        .unwrap()
        .data_envelope
        .unwrap();
        let page = page_message("read", "Quarterly notes".into(), &attachment).unwrap();
        let label = page.data_envelope.clone().unwrap();
        assert_eq!(
            label.provenance.source_tool_name,
            crate::tool_names::CONVERSATION_READ_ATTACHMENT
        );
        assert_eq!(
            label.provenance.source_envelope_ids,
            std::slice::from_ref(&attachment.envelope_id)
        );
        assert_eq!(label.allowed_destinations, attachment.allowed_destinations);
        let inputs = vec![attachment, label];
        let audit = crate::sink_authorizer::SinkProjectionAudit {
            destination,
            envelope_ids: inputs
                .iter()
                .map(|input| input.envelope_id.clone())
                .collect(),
            total_bytes: 32,
        };
        let snapshot =
            crate::model_egress::NativeModelInputSnapshot::capture(&audit, &inputs).unwrap();
        let registration =
            NativeInputPolicyRegistration::capture(&snapshot, SOURCE_CONTRACT_REVISION, 1).unwrap();
        assert_eq!(
            registration.leaves[1].as_ref().map(|leaf| leaf.contract),
            Some(RegisteredSourceContract::NativeControl)
        );
        // The page keeps the attachment's own retention.
        assert!(
            registration
                .complete_leaf_text_policy(&snapshot)
                .unwrap()
                .is_some_and(|policy| policy.history_retention_allowed)
        );
    }
    use crate::conversation_attachment::batch::*;
    #[test]
    fn json_paging_uses_short_ids_and_keeps_original_storage_proof() {
        let source = serde_json::json!({"title":"Observed title","url":"https://example.test/a"});
        let history = crate::result_model_ids::tests::evidence(
            "web_search",
            "search-call",
            serde_json::json!({"query":"test"}),
            serde_json::json!({"results":[source],"padding":"x".repeat(20000)}),
        );
        let result = history.last().unwrap();
        let mut delivery = prepare_delivery_with_forced(
            &DeliveryIdentity {
                conversation_id: "run",
                actor_id: "owner",
                device_id: "device",
                message_id: "message",
                tool_call_id: "search-call",
            },
            vec![OutputPart {
                name: "result".into(),
                content: PartContent::Json(result.text.clone()),
                source_truncated: false,
            }],
            &[true],
            1,
        )
        .unwrap();
        let mut part = delivery.attachments.remove(0);
        part.metadata.source_envelope = result.data_envelope.clone();
        let original = part.content.clone();
        let input = Input {
            attachment_id: part.metadata.attachment_id.clone(),
            cursor: None,
            query: None,
            start_line: None,
            end_line: None,
            regex: true,
            case_sensitive: true,
            context_lines: 0,
            max_bytes: Some(32768),
        };
        let (content, receipt) = text_page(
            &part,
            &input,
            "read-part",
            100000,
            &crate::model_observability::tool::ToolObservation::default(),
        )
        .unwrap();
        assert!(content.contains("search_result_id"));
        assert!(content.contains("source_id"));
        assert_eq!(receipt.projection_version, 2);
        assert_eq!(part.content, original);
        part.metadata.verify(&part.content).unwrap();
        let (again, proof) = text_page(
            &part,
            &input,
            "read-again",
            100000,
            &crate::model_observability::tool::ToolObservation::default(),
        )
        .unwrap();
        assert_eq!(again, content);
        assert_eq!(proof, receipt);
    }
    #[test]
    fn short_page_cursor_survives_unrelated_registration() {
        let (part, mut input) = fixture();
        input.max_bytes = Some(1024);
        let mut references = crate::ui_references::UiReferenceState::default();
        let custom = crate::redaction::CustomRules::none();
        let known = Default::default();
        let (first, _) = text_page_with_references(
            &part,
            &input,
            "first",
            100000,
            None,
            &crate::model_observability::tool::ToolObservation::default(),
            &custom,
            &known,
            &mut references,
        )
        .unwrap();
        let page: ReadPage = serde_json::from_str(&first).unwrap();
        let cursor = page.cursor.unwrap();
        assert_eq!(cursor, "cur1");
        references
            .register_attachment_cursor("other", "other-message", "unrelated-query")
            .unwrap();
        let call = crate::chat::ToolCall {
            id: "next".into(),
            name: crate::tool_names::CONVERSATION_READ_ATTACHMENT.into(),
            arguments_json:
                serde_json::json!({"attachment_id":input.attachment_id,"cursor":cursor}).to_string(),
        };
        let (expanded, _) = references.expand_call(&call).unwrap();
        input.cursor = serde_json::from_str::<serde_json::Value>(&expanded.arguments_json).unwrap()
            ["cursor"]
            .as_str()
            .map(str::to_owned);
        let (second, proof) = text_page_with_references(
            &part,
            &input,
            "second",
            100000,
            None,
            &crate::model_observability::tool::ToolObservation::default(),
            &custom,
            &known,
            &mut references,
        )
        .unwrap();
        let second_page: ReadPage = serde_json::from_str(&second).unwrap();
        assert_ne!(
            page.content.unwrap().start_line,
            second_page.content.unwrap().start_line
        );
        let mut message = ChatMessage::tool_result("page", "second", &second);
        message.attachment_read = Some(Box::new(proof));
        canonical_source(&message).unwrap();
        let projected =
            crate::ui_model_ids::project_request(&crate::seam::ModelRequest::text_only(
                vec![message.clone()],
                crate::prompt::ResponseFormatSpec::None,
            ));
        assert_eq!(projected.messages[0].text, second);
    }

    #[test]
    fn pages_and_receipts_name_registered_attachments_by_alias() {
        let (part, input) = fixture();
        let native = part.metadata.attachment_id.clone();
        let observation = crate::model_observability::tool::ToolObservation::default();
        let mut unregistered = crate::ui_references::UiReferenceState::default();
        let custom = crate::redaction::CustomRules::none();
        let known = Default::default();
        let (content, _) = text_page_with_references(
            &part,
            &input,
            "read",
            100000,
            None,
            &observation,
            &custom,
            &known,
            &mut unregistered,
        )
        .unwrap();
        let page: ReadPage = serde_json::from_str(&content).unwrap();
        assert_eq!(page.attachment_id, native);

        let mut references = crate::ui_references::UiReferenceState::default();
        references
            .register_attachment(&native, &part.metadata.message_id)
            .unwrap();
        let (content, mut receipt) = text_page_with_references(
            &part,
            &input,
            "read",
            100000,
            None,
            &observation,
            &custom,
            &known,
            &mut references,
        )
        .unwrap();
        let page: ReadPage = serde_json::from_str(&content).unwrap();
        assert_eq!(page.attachment_id, "att1");
        assert!(!content.contains(&native));
        assert_eq!(receipt.input.attachment_id, native);

        receipt.consumed = true;
        let mut message = ChatMessage::tool_result("page", "read", &content);
        message.attachment_read = Some(Box::new(receipt));
        release_consumed(std::slice::from_mut(&mut message), &Default::default()).unwrap();
        assert!(message.text.contains(&native));
        let mut projected = message.clone();
        references.project_message(&mut projected);
        let value: serde_json::Value = serde_json::from_str(&projected.text).unwrap();
        assert_eq!(value["attachment_read"]["attachment_id"], "att1");
        assert_eq!(
            value["attachment_read"]["selection"]["attachment_id"],
            "att1"
        );
        assert!(!projected.text.contains(&native));
    }

    fn fixture() -> (PreparedAttachment, Input) {
        let mut delivery = prepare_delivery(
            &DeliveryIdentity {
                conversation_id: "run",
                actor_id: "owner",
                device_id: "device",
                message_id: "message",
                tool_call_id: "call",
            },
            vec![OutputPart {
                name: "result".into(),
                content: PartContent::Text("\"\\\t\n".repeat(9000)),
                source_truncated: false,
            }],
            1,
        )
        .unwrap();
        let part = delivery.attachments.remove(0);
        let input = Input {
            attachment_id: part.metadata.attachment_id.clone(),
            cursor: None,
            query: None,
            start_line: None,
            end_line: None,
            regex: true,
            case_sensitive: true,
            context_lines: 0,
            max_bytes: None,
        };
        (part, input)
    }
    #[test]
    fn a_full_escaped_page_shrinks_to_the_shared_response_limit() {
        let mut delivery = prepare_delivery(
            &DeliveryIdentity {
                conversation_id: "run",
                actor_id: "owner",
                device_id: "device",
                message_id: "message",
                tool_call_id: "call",
            },
            vec![OutputPart {
                name: "result".into(),
                content: PartContent::Text(format!("{}\n", "\"\\".repeat(400)).repeat(100)),
                source_truncated: false,
            }],
            1,
        )
        .unwrap();
        let part = delivery.attachments.remove(0);
        let (_, mut input) = fixture();
        input.attachment_id = part.metadata.attachment_id.clone();
        input.max_bytes = Some(32768);
        let observation = crate::model_observability::tool::ToolObservation::default();
        let framed = |content: &str| {
            crate::ai_agent::history::serialized_tool_response_bytes("read", content, None).unwrap()
        };
        let mut unbounded = crate::ui_references::UiReferenceState::default();
        let custom = crate::redaction::CustomRules::none();
        let known = Default::default();
        let (full, _) = text_page_with_references(
            &part,
            &input,
            "read",
            1_000_000,
            None,
            &observation,
            &custom,
            &known,
            &mut unbounded,
        )
        .unwrap();
        // The default page alone exceeds the shared limit once escaped.
        assert!(framed(&full) > 32768);
        let mut references = crate::ui_references::UiReferenceState::default();
        let (content, receipt) = text_page_with_references(
            &part,
            &input,
            "read",
            1_000_000,
            Some(32768),
            &observation,
            &custom,
            &known,
            &mut references,
        )
        .unwrap();
        assert!(framed(&content) <= 32768);
        let page: ReadPage = serde_json::from_str(&content).unwrap();
        assert!(page.cursor.is_some());
        assert!(receipt.input.max_bytes.unwrap() < 32768);
    }

    #[test]
    fn page_budget_counts_escaped_protocol_text_and_read_receipt_waits_for_consumption() {
        let (part, input) = fixture();
        let (content, receipt) = text_page(
            &part,
            &input,
            "read-call",
            2500,
            &crate::model_observability::tool::ToolObservation::default(),
        )
        .unwrap();
        let mut message = ChatMessage::tool_result("page", "read-call", &content);
        message.attachment_read = Some(Box::new(receipt));
        assert!(crate::trim::model_context_cost(&message) <= 2500);
        let proof = serde_json::to_string(&canonical_source(&message).unwrap()).unwrap();
        let mut messages = vec![message];
        release_consumed(&mut messages, &Default::default()).unwrap();
        assert_eq!(messages[0].text, content);
        mark_consumed(
            &mut messages,
            &std::collections::HashSet::from(["another-page".into()]),
        );
        release_consumed(&mut messages, &Default::default()).unwrap();
        assert_eq!(messages[0].text, content);
        mark_consumed(
            &mut messages,
            &std::collections::HashSet::from(["page".into()]),
        );
        assert_eq!(
            messages[0].text, content,
            "acceptance alone cannot clear a still-running turn"
        );
        release_consumed(&mut messages, &Default::default()).unwrap();
        assert!(messages[0].attachment_read.as_ref().unwrap().released);
        assert_eq!(
            proof,
            serde_json::to_string(&canonical_source(&messages[0]).unwrap()).unwrap()
        );
        assert_eq!(messages[0].tool_call_id.as_deref(), Some("read-call"));
        let receipt = messages[0].text.clone();
        release_consumed(&mut messages, &Default::default()).unwrap();
        assert_eq!(messages[0].text, receipt);
    }

    #[test]
    fn release_is_atomic_and_skips_every_sibling_of_a_protected_call() {
        use crate::{chat::ToolCallRef, model_context::ContextProtectionSet};
        let (part, input) = fixture();
        let (body, mut receipt) = text_page(&part, &input, "a", 2500, &Default::default()).unwrap();
        receipt.consumed = true;
        let mut page = ChatMessage::tool_result("page", "a", &body);
        page.attachment_read = Some(Box::new(receipt));
        page.prepared_context_cost.0 = Some(crate::trim::PreparedMessageCost {
            tokens: 9_000,
            replay_tokens: 0,
        });
        let mut history = vec![
            ChatMessage::agent_tool_calls(
                "caller",
                "",
                ["a", "b"]
                    .map(|id| ToolCallRef {
                        id: id.into(),
                        name: "read".into(),
                        arguments_json: "{}".into(),
                    })
                    .to_vec(),
            ),
            page.clone(),
            ChatMessage::tool_result("sibling", "b", "OK"),
        ];
        for by_call in [false, true] {
            let mut protection = ContextProtectionSet::default();
            if by_call {
                protection.protect_tool_call("b");
            } else {
                protection.protect_message("sibling");
            }
            assert_eq!(release_consumed(&mut history, &protection).unwrap(), 0);
            assert_eq!(history[1], page);
        }
        let mut invalid = page.clone();
        invalid.message_id = "orphan".into();
        invalid.tool_call_id = Some("missing-issuer".into());
        invalid.data_envelope = crate::model_message_labels::model_bound_user_message(
            "label".into(),
            "fixture".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap()
        .data_envelope;
        history.push(invalid);
        assert!(release_consumed(&mut history, &Default::default()).is_err());
        assert_eq!(history[1], page);
        history.pop();
        assert_eq!(
            release_consumed(&mut history, &Default::default()).unwrap(),
            1
        );
        assert!(history[1].prepared_context_cost.0.is_none());
        assert!(history[1].text.contains("its body was released"));
        assert_eq!(
            release_consumed(&mut history, &Default::default()).unwrap(),
            0
        );
    }
    #[test]
    fn image_read_accepts_the_prepared_arguments_of_a_bare_attachment_id() {
        let mut prepared = serde_json::json!({"attachment_id":"visual-1"});
        crate::model_input::fill_versions(
            crate::tool_names::CONVERSATION_READ_ATTACHMENT,
            &mut prepared,
        );
        assert_eq!(prepared["max_bytes"], serde_json::json!(32768));
        let input: Input = serde_json::from_value(prepared).unwrap();
        input.validate_image().unwrap();
    }
    #[test]
    fn incompatible_selectors_and_insufficient_budget_fail_without_an_empty_page() {
        let (part, mut input) = fixture();
        input.query = Some("x".into());
        input.start_line = Some(1);
        assert!(input.request().is_err());
        input.start_line = None;
        assert!(input.validate_image().is_err());
        input.query = None;
        assert!(
            text_page(
                &part,
                &input,
                "call",
                20,
                &crate::model_observability::tool::ToolObservation::default()
            )
            .is_err()
        );
    }

    fn text_attachment(text: String) -> (PreparedAttachment, Input) {
        let mut delivery = prepare_delivery(
            &DeliveryIdentity {
                conversation_id: "run",
                actor_id: "owner",
                device_id: "device",
                message_id: "message",
                tool_call_id: "call",
            },
            vec![OutputPart {
                name: "result".into(),
                content: PartContent::Text(text),
                source_truncated: false,
            }],
            1,
        )
        .unwrap();
        let part = delivery.attachments.remove(0);
        let input = Input {
            attachment_id: part.metadata.attachment_id.clone(),
            cursor: None,
            query: None,
            start_line: None,
            end_line: None,
            regex: true,
            case_sensitive: true,
            context_lines: 0,
            max_bytes: None,
        };
        (part, input)
    }

    /// Every page of one selection, following cursors.
    fn all_pages(part: &PreparedAttachment, input: &Input, sizes: &[usize]) -> Vec<ReadPage> {
        let mut input = input.clone();
        let mut pages = Vec::new();
        for index in 0.. {
            input.max_bytes = Some(sizes[index % sizes.len()]);
            let (content, _) = text_page(
                part,
                &input,
                "read",
                1_000_000,
                &crate::model_observability::tool::ToolObservation::default(),
            )
            .unwrap();
            let page: ReadPage = serde_json::from_str(&content).unwrap();
            input.cursor = page.cursor.clone();
            let more = page.has_more;
            pages.push(page);
            if !more {
                break;
            }
        }
        pages
    }

    fn page_text(page: &ReadPage) -> String {
        page.content
            .iter()
            .map(|content| content.text.as_str())
            .chain(page.lines.iter().map(|line| line.text.as_str()))
            .collect()
    }

    fn joined(pages: &[ReadPage]) -> String {
        pages.iter().map(page_text).collect()
    }

    const KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAE\nbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZWQy\nNTUxOQAAACDsecretmiddlelineXYZ0123456\n-----END OPENSSH PRIVATE KEY-----\n";

    fn credential_text() -> String {
        format!(
            "{}{KEY}token AKIA{} end\npassword=hunter2\n{}",
            "filler line before the key\n".repeat(800),
            "QWER".repeat(4),
            "filler line after the key\n".repeat(800),
        )
    }

    #[test]
    fn pages_never_carry_credentials_whatever_the_page_size() {
        let (part, input) = text_attachment(credential_text());
        for sizes in [&[32768][..], &[7], &[64, 13, 200]] {
            let pages = all_pages(&part, &input, sizes);
            let text = joined(&pages);
            for secret in [
                "b3BlbnNzaC1rZXkt",
                "secretmiddleline",
                "AKIAQWER",
                "QWERQWER",
                "hunter2",
            ] {
                assert!(!text.contains(secret), "{sizes:?}: {secret}");
                assert!(pages.iter().all(|page| !page_text(page).contains(secret)));
            }
            // Paging reproduces the derived view exactly.
            assert_eq!(
                text,
                crate::redaction::redact_model_text(
                    &credential_text(),
                    &crate::redaction::CustomRules::none()
                )
            );
            assert!(text.contains("<redacted:private_key>\ntoken <redacted:aws_access_key> end\npassword=<redacted:password>\n"));
        }
        // Owner reads keep the original bytes.
        let mut owner = input.clone();
        owner.query = Some("hunter2".into());
        let owner = read_page(&part.metadata, &part.content, &owner.request().unwrap()).unwrap();
        assert_eq!(owner.lines[0].text, "password=hunter2\n");
    }

    #[test]
    fn line_ranges_and_searches_select_from_the_redacted_view() {
        let (part, mut input) = text_attachment(credential_text());
        // The derived view has a single line where the key was.
        input.start_line = Some(801);
        input.end_line = Some(802);
        let text = joined(&all_pages(&part, &input, &[32768]));
        assert_eq!(
            text,
            "<redacted:private_key>\ntoken <redacted:aws_access_key> end\n"
        );
        input.start_line = None;
        input.end_line = None;
        input.query = Some("hunter2".into());
        let pages = all_pages(&part, &input, &[32768]);
        assert!(pages.iter().all(|page| page.lines.is_empty()));
        input.query = Some("password=hunter2|password".into());
        let (content, _) = text_page(
            &part,
            &input,
            "search",
            1_000_000,
            &crate::model_observability::tool::ToolObservation::default(),
        )
        .unwrap();
        let page: ReadPage = serde_json::from_str(&content).unwrap();
        assert_eq!(page.lines.len(), 1);
        assert_eq!(page.lines[0].text, "password=<redacted:password>\n");
        // Neither the query nor synthetic keyword indices may be exposed.
        let projected =
            crate::ui_model_ids::project_request(&crate::seam::ModelRequest::text_only(
                vec![ChatMessage::tool_result("page", "search", &content)],
                crate::prompt::ResponseFormatSpec::None,
            ));
        assert!(!projected.messages[0].text.contains("hunter2"));
        let echoed: ReadPage = serde_json::from_str(&projected.messages[0].text).unwrap();
        assert!(echoed.queries.is_empty());
        assert!(echoed.lines[0].matched_queries.is_empty());
    }

    #[test]
    fn a_grown_view_of_a_truncated_attachment_keeps_its_storage_flag() {
        // Short values grow when replaced, so the view exceeds the storage cap.
        let text = "password=x\n".repeat(super::super::MAX_TEXT_BYTES / 11 + 10);
        let (part, mut input) = text_attachment(text);
        assert!(part.metadata.storage_truncated);
        let view = crate::redaction::redact_model_text(
            std::str::from_utf8(&part.content).unwrap(),
            &crate::redaction::CustomRules::none(),
        )
        .into_owned();
        assert!(view.len() > super::super::MAX_TEXT_BYTES);
        input.max_bytes = Some(32768);
        let (content, receipt) = text_page(
            &part,
            &input,
            "read",
            1_000_000,
            &crate::model_observability::tool::ToolObservation::default(),
        )
        .unwrap();
        let page: ReadPage = serde_json::from_str(&content).unwrap();
        assert!(page.storage_truncated);
        assert!(page.has_more);
        assert!(
            page.content
                .unwrap()
                .text
                .split_inclusive('\n')
                .all(|line| line == "password=<redacted:password>\n" || !line.ends_with('\n'))
        );
        assert_eq!(receipt.projection_version, 2);
        part.metadata.verify(&part.content).unwrap();
    }

    #[test]
    fn full_view_applies_custom_rules_and_owner_secrets_across_pages_and_invalidates_stale_cursors()
    {
        let custom_secret = "acme_0123456789abcdef0123456789abcdef";
        let owner_secret = "owner-top-secret-phrase-42";
        let body = format!(
            "header line\n{custom_secret}\n{owner_secret}\n{}",
            "padding line\n".repeat(1400)
        );
        let prepared_upload =
            super::super::upload::prepare_upload("notes.log", body.as_bytes()).unwrap();
        let part = super::super::upload::attachment_record(
            "up-redact-1",
            "run",
            "owner",
            "",
            "message",
            None,
            &prepared_upload,
            1,
        )
        .unwrap();
        let mut input = Input {
            attachment_id: part.metadata.attachment_id.clone(),
            cursor: None,
            query: None,
            start_line: None,
            end_line: None,
            regex: true,
            case_sensitive: true,
            context_lines: 0,
            max_bytes: Some(28),
        };
        let custom = crate::redaction::CustomRules::compile(
            1,
            &[crate::redaction::CustomRule {
                kind: "acme_tok".into(),
                matcher: crate::redaction::CustomMatcher::Pattern("acme_[0-9a-f]{32}".into()),
            }],
        )
        .unwrap();
        let known =
            crate::redaction::KnownSecrets::new([("abcdefghijklmnop".into(), owner_secret.into())]);
        let obs = crate::model_observability::tool::ToolObservation::default();
        let mut refs = crate::ui_references::UiReferenceState::default();

        let (p1_wire, _) = text_page_with_references(
            &part, &input, "r1", 100_000, None, &obs, &custom, &known, &mut refs,
        )
        .unwrap();
        let p1: ReadPage = serde_json::from_str(&p1_wire).unwrap();
        assert!(!p1_wire.contains(custom_secret) && !p1_wire.contains(owner_secret));
        let cur1 = p1.cursor.clone().unwrap();

        let call = crate::chat::ToolCall {
            id: "r2".into(),
            name: crate::tool_names::CONVERSATION_READ_ATTACHMENT.into(),
            arguments_json: serde_json::json!({
                "attachment_id": input.attachment_id,
                "cursor": cur1
            })
            .to_string(),
        };
        let (expanded, _) = refs.expand_call(&call).unwrap();
        input.cursor = serde_json::from_str::<serde_json::Value>(&expanded.arguments_json).unwrap()
            ["cursor"]
            .as_str()
            .map(str::to_owned);

        let (p2_wire, _) = text_page_with_references(
            &part, &input, "r2", 100_000, None, &obs, &custom, &known, &mut refs,
        )
        .unwrap();
        assert!(!p2_wire.contains(custom_secret) && !p2_wire.contains(owner_secret));
        assert!(p2_wire.contains("<redacted:acme_tok>") || p1_wire.contains("<redacted:acme_tok>"));

        // Changing custom rules or adding an owner secret invalidates the old cursor.
        let other_known = crate::redaction::KnownSecrets::new([
            ("abcdefghijklmnop".into(), owner_secret.into()),
            ("qrstuvwxyz234567".into(), "header line".into()),
        ]);
        assert!(
            text_page_with_references(
                &part,
                &input,
                "r3",
                100_000,
                None,
                &obs,
                &custom,
                &other_known,
                &mut refs,
            )
            .is_err()
        );
        assert!(
            text_page_with_references(
                &part,
                &input,
                "r4",
                100_000,
                None,
                &obs,
                &crate::redaction::CustomRules::none(),
                &known,
                &mut refs,
            )
            .is_err()
        );
    }

    #[test]
    fn two_mib_upload_redacted_read_and_search() {
        let mut raw = String::with_capacity(super::super::MAX_UPLOAD_BYTES);
        let line = "2026-12-09T10:00:00Z INFO request completed ok without errors 0123456789\n";
        while raw.len() + 256 < super::super::MAX_UPLOAD_BYTES {
            raw.push_str(line);
        }
        raw.push_str(
            "ERROR needle_match acme_0123456789abcdef0123456789abcdef owner-top-secret-phrase-42\n",
        );
        let prepared = super::super::upload::prepare_upload("large.log", raw.as_bytes()).unwrap();
        let part = super::super::upload::attachment_record(
            "up-bench-1",
            "run",
            "owner",
            "",
            "message",
            None,
            &prepared,
            1,
        )
        .unwrap();
        let custom = crate::redaction::CustomRules::compile(
            1,
            &[crate::redaction::CustomRule {
                kind: "acme_tok".into(),
                matcher: crate::redaction::CustomMatcher::Pattern("acme_[0-9a-f]{32}".into()),
            }],
        )
        .unwrap();
        let known = crate::redaction::KnownSecrets::new([(
            "abcdefghijklmnop".into(),
            "owner-top-secret-phrase-42".into(),
        )]);
        let obs = crate::model_observability::tool::ToolObservation::default();
        let mut refs = crate::ui_references::UiReferenceState::default();

        let page_input = Input {
            attachment_id: part.metadata.attachment_id.clone(),
            cursor: None,
            query: None,
            start_line: Some(1),
            end_line: None,
            regex: true,
            case_sensitive: true,
            context_lines: 0,
            max_bytes: None,
        };
        let (page_wire, _) = text_page_with_references(
            &part,
            &page_input,
            "b1",
            100_000,
            None,
            &obs,
            &custom,
            &known,
            &mut refs,
        )
        .unwrap();
        assert!(!page_wire.is_empty());

        let search_input = Input {
            query: Some("needle_match".into()),
            start_line: None,
            ..page_input
        };
        let (search_wire, _) = text_page_with_references(
            &part,
            &search_input,
            "b2",
            100_000,
            None,
            &obs,
            &custom,
            &known,
            &mut refs,
        )
        .unwrap();
        assert!(search_wire.contains("needle_match"));
        assert!(search_wire.contains("<redacted:acme_tok>"));
        assert!(!search_wire.contains("owner-top-secret-phrase-42"));
    }
}
