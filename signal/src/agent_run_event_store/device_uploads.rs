//! Off-transaction verification and in-transaction `file_scope` registration
//! for files streamed directly to a device's session upload directory.

use std::collections::{BTreeMap, BTreeSet};

use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    ai_agent::{DeviceUploadInput, validate_device_uploads},
    computer_use::{FileDirectoryResolveParams, ObjectRef, VerifiedSessionFile},
};
use desk_diagnose_core::{
    conversation_key::is_valid_client_conversation_id,
    device_privacy_prompt,
    file_scope::{
        DirectoryConsentSource, DirectoryConsentState, DirectoryProposal, FileScopeError,
        MAX_SESSION_DIRECTORY_RECORDS,
    },
    session::{DeviceUploadRef, PersistedAgentSession},
};
use desk_utils::error::DeskErrorCode;
use sha2::{Digest, Sha256};

use crate::config::connection::DatabaseConnection;
use desk_signal_facade::model::connection::SharedConnectionMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDeviceUploadDir {
    pub device_ref: String,
    pub device_id: String,
    pub canonical_path: String,
    pub directory: ObjectRef,
    pub files: Vec<VerifiedSessionFile>,
}

pub(crate) fn unavailable_error(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: Some(DeskErrorCode::AI_DEVICE_UPLOAD_UNAVAILABLE.code()),
    }
}

fn invalid_input(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: Some(DeskErrorCode::INVALID_PARAMS.code()),
    }
}

fn map_resolve_error(error: AgentError) -> AgentError {
    if device_privacy_prompt::directory_message(error.error_code).is_some() {
        device_privacy_prompt::owner_error(error)
    } else {
        unavailable_error(error.message)
    }
}

/// Validates and authoritatively resolves all requested `device_uploads`
/// against their target devices outside any database admission transaction.
pub(crate) async fn verify_device_uploads(
    db: &DatabaseConnection,
    connections: &SharedConnectionMap,
    actor_id: &str,
    target_device_id: &str,
    target_refs: &[String],
    client_conversation_id: Option<&str>,
    inputs: &[DeviceUploadInput],
) -> Result<Vec<VerifiedDeviceUploadDir>, AgentError> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    validate_device_uploads(inputs).map_err(invalid_input)?;
    let session_key = client_conversation_id
        .map(str::trim)
        .filter(|id| is_valid_client_conversation_id(id))
        .ok_or_else(|| invalid_input("Device uploads require a valid client conversation id"))?;

    let targetless = target_device_id.is_empty();
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for item in inputs {
        if targetless {
            if !target_refs.contains(&item.device_ref) {
                return Err(invalid_input(
                    "Device upload target is not selected in this conversation",
                ));
            }
        } else if item.device_ref != target_device_id {
            return Err(invalid_input(
                "Device upload target does not match the conversation device",
            ));
        }
        if seen
            .entry(item.device_ref.clone())
            .or_default()
            .insert(item.file_name.clone())
        {
            grouped
                .entry(item.device_ref.clone())
                .or_default()
                .push(item.file_name.clone());
        }
    }

    if targetless {
        let refs: Vec<String> = grouped.keys().cloned().collect();
        let eligible = super::eligible_request_device_ids(db, &refs).await?;
        if eligible.len() != refs.len() {
            return Err(unavailable_error(
                "Selected device is unavailable for session file verification",
            ));
        }
    }

    let mut targets: Vec<(String, String, Vec<String>)> = Vec::with_capacity(grouped.len());
    {
        let map = connections.read().await;
        for (device_ref, expected_files) in grouped {
            let conn_id = map
                .current_oss_server(&device_ref)
                .filter(|state| {
                    !state.lifecycle.is_retired()
                        && state
                            .model
                            .ai_agent_settings
                            .as_ref()
                            .is_some_and(|settings| settings.enabled)
                })
                .map(|state| state.model.connection_id.clone())
                .ok_or_else(|| {
                    unavailable_error("Target device is offline or AI Agent is disabled")
                })?;
            targets.push((device_ref, conn_id, expected_files));
        }
    }

    let session_key_owned = session_key.to_owned();
    let futures = targets
        .into_iter()
        .map(|(device_ref, conn_id, expected_files)| {
            let session_key = session_key_owned.clone();
            async move {
                let params = FileDirectoryResolveParams::AgentSession {
                    session_key,
                    expected_files: expected_files.clone(),
                };
                let resolved = crate::remote_tool_edge::directory::resolve_candidate(
                    connections,
                    &conn_id,
                    actor_id,
                    &device_ref,
                    &params,
                )
                .await
                .map_err(map_resolve_error)?;
                for name in &expected_files {
                    if !resolved
                        .verified_files
                        .iter()
                        .any(|file| &file.file_name == name)
                    {
                        return Err(unavailable_error(format!(
                            "Uploaded file is missing on the device: {name}"
                        )));
                    }
                }
                Ok::<_, AgentError>(VerifiedDeviceUploadDir {
                    device_ref: device_ref.clone(),
                    device_id: device_ref,
                    canonical_path: resolved.canonical_path,
                    directory: resolved.directory,
                    files: resolved.verified_files,
                })
            }
        });

    futures_util::future::try_join_all(futures).await
}

fn directory_request_id(event_id: &str, device_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(event_id.as_bytes());
    hasher.update([0]);
    hasher.update(device_id.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    format!("devup-{}", &hex[..24])
}

pub(crate) fn matches_message_device_uploads(
    session: &PersistedAgentSession,
    message_id: &str,
    requested: &[DeviceUploadInput],
) -> bool {
    let mut bound = session
        .device_uploads
        .iter()
        .filter(|upload| upload.message_id == message_id);
    for input in requested {
        let Some(existing) = bound.next() else {
            return false;
        };
        if existing.device_ref != input.device_ref || existing.file_name != input.file_name {
            return false;
        }
    }
    bound.next().is_none()
}

/// Ensures each verified session upload directory has an `Approved`
/// `file_scope` entry (appending a new `OwnerSelection` record if absent or
/// previously revoked), refreshes `ui_references`, and appends
/// `DeviceUploadRef` items to `session`.
pub(crate) fn register_in_session(
    session: &mut PersistedAgentSession,
    event_id: &str,
    message_id: &str,
    requested: &[DeviceUploadInput],
    verified: &[VerifiedDeviceUploadDir],
    now_unix_ms: u64,
) -> Result<(), AgentError> {
    if requested.is_empty() {
        return Ok(());
    }
    let mut dir_requests: BTreeMap<String, (String, &VerifiedDeviceUploadDir)> = BTreeMap::new();
    for dir in verified {
        let subject = session
            .file_scope_subject(&session.actor_id, &dir.device_id, &session.conversation_id)
            .map_err(|error| super::internal(format!("device upload scope subject: {error:?}")))?;
        let existing_request_id = session
            .file_scope
            .records()
            .iter()
            .rev()
            .find(|record| {
                record.device_id == dir.device_id
                    && record.proposal.canonical_path == dir.canonical_path
                    && record.state == DirectoryConsentState::Approved
            })
            .map(|record| record.proposal.request_id.clone());
        let request_id = if let Some(request_id) = existing_request_id {
            request_id
        } else {
            let request_id = directory_request_id(event_id, &dir.device_id);
            let proposal = DirectoryProposal {
                source_directory_handle: None,
                request_id: request_id.clone(),
                requested_path: dir.canonical_path.clone(),
                canonical_path: dir.canonical_path.clone(),
                directory: dir.directory.clone(),
                purpose: "Session uploaded files".into(),
                source: DirectoryConsentSource::OwnerSelection,
            };
            let rev = session.file_scope.revision();
            session
                .file_scope
                .propose(&subject, rev, proposal, now_unix_ms)
                .map_err(map_file_scope_error)?;
            let rev = session.file_scope.revision();
            session
                .file_scope
                .decide(&subject, rev, &request_id, true, now_unix_ms)
                .map_err(map_file_scope_error)?;
            request_id
        };
        dir_requests.insert(dir.device_ref.clone(), (request_id, dir));
    }

    session
        .ui_references
        .observe_file_directories(&session.file_scope)?;

    let mut refs = Vec::with_capacity(requested.len());
    for input in requested {
        let (request_id, dir) = dir_requests
            .get(&input.device_ref)
            .ok_or_else(|| unavailable_error("Uploaded file directory was not verified"))?;
        let file = dir
            .files
            .iter()
            .find(|file| file.file_name == input.file_name)
            .ok_or_else(|| unavailable_error("Uploaded file was not verified on device"))?;
        let short = uuid::Uuid::new_v4().simple().to_string();
        refs.push(DeviceUploadRef {
            upload_id: format!("du-{}", &short[..12]),
            message_id: message_id.to_owned(),
            device_ref: input.device_ref.clone(),
            directory_request_id: request_id.clone(),
            file_name: file.file_name.clone(),
            canonical_path: dir.canonical_path.clone(),
            size_bytes: file.size_bytes,
        });
    }
    session.admit_device_uploads(refs);
    Ok(())
}

fn map_file_scope_error(error: FileScopeError) -> AgentError {
    match error {
        FileScopeError::CapacityExceeded => invalid_input(format!(
            "Session directory approval limit reached ({MAX_SESSION_DIRECTORY_RECORDS}); revoke unused directories first"
        )),
        other => super::internal(format!(
            "device upload directory approval failed: {other:?}"
        )),
    }
}
