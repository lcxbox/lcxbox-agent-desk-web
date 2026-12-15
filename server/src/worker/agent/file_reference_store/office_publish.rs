//! Common copy limits and publication outcome for all supported Office formats.
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::unix_publish::publish_bounded as publish_inner;
#[cfg(windows)]
use super::windows_publish::publish_inner;
use super::*;

#[derive(Debug)]
pub enum PublishFailure {
    NotCreated(AgentError),
    OutcomeUnknown(AgentError),
}

impl PublishFailure {
    pub fn into_error(self) -> AgentError {
        match self {
            Self::NotCreated(error) | Self::OutcomeUnknown(error) => error,
        }
    }
}

/// Call only after exact-action admission; never retry OutcomeUnknown.
pub fn publish_pptx(
    directory: &ObjectRef,
    file_name: &str,
    bytes: &[u8],
    claim: impl FnOnce() -> Result<(), AgentError>,
) -> Result<CreatedTextArtifact, PublishFailure> {
    if !desk_agent_protocol::computer_use::office_batch::valid_pptx_leaf(file_name) {
        return Err(PublishFailure::NotCreated(error(
            AgentErrorKind::InvalidInput,
            "PPTX output requires one safe .pptx leaf name",
            false,
        )));
    }
    publish(directory, file_name, bytes, 16 * 1024 * 1024, 255, claim)
}

/// Call only after exact-action admission; the caller verifies DOCX semantics.
pub fn publish_docx(
    directory: &ObjectRef,
    file_name: &str,
    bytes: &[u8],
    claim: impl FnOnce() -> Result<(), AgentError>,
) -> Result<CreatedTextArtifact, PublishFailure> {
    if !desk_agent_protocol::computer_use::office_batch::valid_docx_leaf(file_name) {
        return Err(PublishFailure::NotCreated(error(
            AgentErrorKind::InvalidInput,
            "DOCX output requires one safe .docx leaf name",
            false,
        )));
    }
    publish(directory, file_name, bytes, 16 * 1024 * 1024, 255, claim)
}

/// Caller owns formula calculation and content checks before create-new publication.
pub fn publish_xlsx(
    directory: &ObjectRef,
    file_name: &str,
    bytes: &[u8],
    claim: impl FnOnce() -> Result<(), AgentError>,
) -> Result<CreatedTextArtifact, PublishFailure> {
    if !desk_agent_protocol::computer_use::office_batch::valid_xlsx_leaf(file_name) {
        return Err(PublishFailure::NotCreated(error(
            AgentErrorKind::InvalidInput,
            "XLSX output requires one safe .xlsx leaf name",
            false,
        )));
    }
    publish(directory, file_name, bytes, 16 * 1024 * 1024, 255, claim)
}

pub(super) fn publish(
    directory: &ObjectRef,
    file_name: &str,
    bytes: &[u8],
    max_bytes: usize,
    max_name_bytes: usize,
    claim: impl FnOnce() -> Result<(), AgentError>,
) -> Result<CreatedTextArtifact, PublishFailure> {
    let mut created = false;
    publish_inner(
        directory,
        file_name,
        bytes,
        max_bytes,
        max_name_bytes,
        &mut created,
        claim,
    )
    .map_err(|error| {
        if created {
            PublishFailure::OutcomeUnknown(error)
        } else {
            PublishFailure::NotCreated(error)
        }
    })
}
