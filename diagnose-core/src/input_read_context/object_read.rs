//! Exact object operations, bounds and lineage shared by both central hosts.

use super::ReadContextSelection;
use crate::{
    chat::ToolCall,
    context_attachment::{ContextAttachment, ContextAttachmentKind},
    read_tools::build_read_operation,
    seam::ToolRunOutput,
};
use desk_agent_protocol::{
    AgentError, AgentErrorKind, ContextKind, OperationInput, ReadContextInput,
    computer_use::{ObjectKind, ObjectRef},
    data_lineage::{ContentRef, DataEnvelope, DestinationIdentity, RetentionBoundary},
};

/// Pure projection of an original selection validated by the owning store.
/// Runtimes must separately recheck durable input, subject and current objects
/// around I/O; this value neither grants authority nor owns a transaction.
pub struct ObjectReadBinding<'a> {
    pub original: &'a ReadContextSelection,
    pub device_id: &'a str,
    pub destination: &'a DestinationIdentity,
    pub now_unix_ms: u64,
}

/// Saved documents require a verified file source.
pub fn is_batch_document_read(name: &str) -> bool {
    matches!(
        name,
        "presentation_inspect_file" | "document_inspect_file" | "spreadsheet_inspect_cell"
    )
}

pub fn requires_objects(name: &str) -> bool {
    super::live_read::target_kind(name).is_some() || name == "terminal_read_output"
}

/// Most object tools always require an owner selection. Current-screen capture
/// additionally becomes object-bound when the owner attached one window; an
/// ordinary display capture remains valid without a window attachment.
pub fn uses_selected_objects(name: &str, objects: &[ContextAttachment], device_id: &str) -> bool {
    requires_objects(name)
        || (name == crate::tool_names::DESKTOP_CAPTURE_SCREEN
            && objects.iter().any(|object| {
                object.device_id == device_id
                    && object.kind == ContextAttachmentKind::WindowSelection
            }))
}

/// Object selection enables only reads; live-document and batch tools still
/// require their separate explicit capability selection.
pub fn implicit_object_tool(name: &str, objects: &[ContextAttachment]) -> bool {
    objects
        .iter()
        .any(|object| supports_implicit_object(name, object.kind))
}

pub(crate) fn supports_implicit_object(name: &str, kind: ContextAttachmentKind) -> bool {
    match name {
        "terminal_read_output" => kind == ContextAttachmentKind::TerminalSessionRef,
        crate::tool_names::DESKTOP_CAPTURE_SCREEN => kind == ContextAttachmentKind::WindowSelection,
        _ => false,
    }
}

impl ObjectReadBinding<'_> {
    pub(crate) fn selected(&self, call: &ToolCall) -> Result<Vec<&ContextAttachment>, AgentError> {
        if !self.original.tool_names.contains(&call.name) {
            return Err(denied());
        }
        if call.name == "terminal_read_output" && !self.original.terminal_outputs.is_empty() {
            let item = self
                .original
                .terminal_outputs
                .iter()
                .find(|item| item.attachment_id == call.id && item.device_id == self.device_id)
                .ok_or_else(denied)?;
            if !item.is_active_at(self.now_unix_ms)
                || !crate::model_egress::bound_to(
                    &item.envelope.allowed_destinations,
                    self.destination,
                )
            {
                return Err(denied());
            }
            return Ok(vec![item]);
        }
        let kind = match call.name.as_str() {
            "terminal_read_output" => ContextAttachmentKind::TerminalSessionRef,
            crate::tool_names::DESKTOP_CAPTURE_SCREEN => ContextAttachmentKind::WindowSelection,
            _ => return Err(denied()),
        };
        let selected: Vec<_> = self
            .original
            .object_attachments
            .iter()
            .filter(|object| object.device_id == self.device_id && object.kind == kind)
            .collect();
        if selected.is_empty()
            || (kind == ContextAttachmentKind::WindowSelection && selected.len() != 1)
        {
            return Err(denied());
        }
        for object in &selected {
            if !object.is_active_at(self.now_unix_ms)
                || !crate::model_egress::bound_to(
                    &object.envelope.allowed_destinations,
                    self.destination,
                )
            {
                return Err(denied());
            }
        }
        Ok(selected)
    }

    pub fn bind(&self, call: &ToolCall, input: &mut OperationInput) -> Result<(), AgentError> {
        if super::live_read::target_kind(&call.name).is_some() {
            return super::live_read::bind(
                self.original,
                self.device_id,
                call,
                input,
                self.now_unix_ms,
            );
        }
        let selected = self.selected(call)?;
        let refs = selected
            .iter()
            .map(|object| {
                serde_json::from_str::<ObjectRef>(&object.object_ref.opaque_token)
                    .map_err(|_| denied())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let bytes = selected
            .iter()
            .map(|object| object.bounds.max_bytes as u32)
            .min()
            .ok_or_else(denied)?;
        let objects = selected
            .iter()
            .map(|object| object.bounds.max_objects)
            .min()
            .ok_or_else(denied)?;
        if refs.len() > objects as usize {
            return Err(denied());
        }
        let OperationInput::ReadContext(ReadContextInput { kind }) = input else {
            return Err(denied());
        };
        match (call.name.as_str(), kind) {
            ("terminal_read_output", ContextKind::TerminalOutputInspect(params)) => {
                params.selection_ids = selected
                    .iter()
                    .map(|item| item.attachment_id.clone())
                    .collect();
                params.roots = refs;
                params.max_bytes = params.max_bytes.min(bytes);
            }
            (
                crate::tool_names::DESKTOP_CAPTURE_SCREEN,
                ContextKind::ScreenCaptureCurrent(params),
            ) => {
                if refs[0].object_kind != ObjectKind::Window
                    || params
                        .window
                        .as_ref()
                        .is_some_and(|window| window != &refs[0])
                {
                    return Err(denied());
                }
                params.window = Some(refs[0].clone());
            }
            _ => return Err(denied()),
        }
        Ok(())
    }

    pub fn expiry(&self, call: &ToolCall) -> Result<u64, AgentError> {
        if super::live_read::target_kind(&call.name).is_some() {
            return super::live_read::expiry(
                self.original,
                super::live_read::target(
                    self.original,
                    self.device_id,
                    &call.name,
                    self.now_unix_ms,
                )?,
            );
        }
        let expiry = self
            .selected(call)?
            .iter()
            .map(|object| {
                object.expires_at_unix_ms.min(
                    object
                        .envelope
                        .retention
                        .expires_at_unix_ms
                        .unwrap_or(u64::MAX),
                )
            })
            .min()
            .ok_or_else(denied)?;
        let expiry = if let Some(scope_expiry) = &self.original.expires_at {
            expiry.min(
                u64::try_from(
                    desk_utils::datetime::parse_rfc3339(scope_expiry)
                        .map(desk_utils::datetime::unix_millis)
                        .map_err(|_| denied())?,
                )
                .map_err(|_| denied())?,
            )
        } else {
            expiry
        };
        if expiry <= self.now_unix_ms {
            return Err(denied());
        }
        Ok(expiry)
    }

    pub fn label(
        &self,
        call: &ToolCall,
        output: &ToolRunOutput,
        mut envelope: DataEnvelope,
    ) -> Result<DataEnvelope, AgentError> {
        if super::live_read::target_kind(&call.name).is_some() {
            return super::live_read::label(self, call, output, envelope);
        }
        let selected = self.selected(call)?;
        let (_, mut input) = build_read_operation(call)?;
        self.bind(call, &mut input)?;
        let OperationInput::ReadContext(ReadContextInput { kind }) = input else {
            return Err(denied());
        };
        let max_bytes = u64::from(match kind {
            ContextKind::TerminalOutputInspect(params) => params.max_bytes,
            ContextKind::ScreenCaptureCurrent(_) => selected
                .iter()
                .map(|object| object.bounds.max_bytes as u32)
                .min()
                .ok_or_else(denied)?,
            _ => return Err(denied()),
        });
        if (call.name != crate::tool_names::DESKTOP_CAPTURE_SCREEN
            && output.image_data_url.is_some())
            || output.content.len() as u64 > max_bytes
        {
            return Err(denied());
        }
        let expiry = self.expiry(call)?;
        if call.name != crate::tool_names::DESKTOP_CAPTURE_SCREEN {
            envelope.provenance.source_object_id = None;
        }
        envelope.provenance.source_envelope_ids = selected
            .iter()
            .map(|object| object.envelope.envelope_id.clone())
            .collect();
        envelope.allowed_destinations = vec![(*self.destination).clone()];
        envelope.retention = envelope.retention.most_restrictive(RetentionBoundary {
            expires_at_unix_ms: Some(expiry),
            delete_with_run: false,
        });
        for object in selected {
            envelope.sensitivity = envelope.sensitivity.max(object.envelope.sensitivity);
            envelope.retention = envelope
                .retention
                .most_restrictive(object.envelope.retention);
        }
        if let ContentRef::EphemeralObservation {
            expires_at_unix_ms, ..
        } = &mut envelope.content
        {
            *expires_at_unix_ms = (*expires_at_unix_ms).min(expiry);
        }
        envelope.validate().map_err(|_| denied())?;
        Ok(envelope)
    }
}

fn denied() -> AgentError {
    AgentError {
        kind: AgentErrorKind::PermissionDenied,
        message: "original object selection is unavailable for this read".into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}
