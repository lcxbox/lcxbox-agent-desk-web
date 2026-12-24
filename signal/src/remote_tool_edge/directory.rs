//! Owner metadata selection without a content read or a tool grant.

use super::*;
use desk_agent_protocol::computer_use::FileDirectoryResolveOutput;
use desk_agent_protocol::{Capability, OperationOutput, ReadContextOutput};

pub(crate) async fn resolve_candidate(
    connections: &SharedConnectionMap,
    target_connection_id: &str,
    actor_id: &str,
    device_id: &str,
    candidate: &desk_agent_protocol::computer_use::FileDirectoryResolveParams,
) -> Result<FileDirectoryResolveOutput, AgentError> {
    let fail = || {
        error(
            AgentErrorKind::InvalidInput,
            "Invalid directory resolution receipt",
            false,
            true,
        )
    };
    match candidate {
        desk_agent_protocol::computer_use::FileDirectoryResolveParams::Path { path }
            if path.trim().is_empty()
                || path.len() > 4096
                || path.chars().any(char::is_control) =>
        {
            return Err(fail());
        }
        desk_agent_protocol::computer_use::FileDirectoryResolveParams::AgentSession {
            session_key,
            expected_files,
        } if !desk_diagnose_core::conversation_key::is_valid_client_conversation_id(
            session_key,
        ) || expected_files.is_empty()
            || expected_files.len() > desk_agent_protocol::ai_agent::MAX_DEVICE_UPLOADS_PER_ASK
            || expected_files.iter().any(|name| {
                !desk_agent_protocol::ai_agent::is_valid_device_upload_file_name(name)
            }) =>
        {
            return Err(fail());
        }
        _ => {}
    }
    match request_selection(
        connections,
        target_connection_id,
        actor_id,
        device_id,
        ContextKind::FileDirectoryResolve(candidate.clone()),
    )
    .await?
    {
        ReadContextOutput::FileDirectoryResolve(value) => Ok(value),
        _ => Err(fail()),
    }
}

pub(crate) async fn terminal_selection(
    connections: &SharedConnectionMap,
    target_connection_id: &str,
    actor_id: &str,
    device_id: &str,
    selection: desk_agent_protocol::computer_use::TerminalOutputSelection,
) -> Result<(), AgentError> {
    let expected = selection.selection_id().to_owned();
    match request_selection(
        connections,
        target_connection_id,
        actor_id,
        device_id,
        ContextKind::TerminalOutputSelection(selection),
    )
    .await?
    {
        ReadContextOutput::TerminalOutputSelected(id) if id == expected => Ok(()),
        _ => Err(error(
            AgentErrorKind::InvalidInput,
            "Invalid terminal selection receipt",
            false,
            false,
        )),
    }
}

async fn request_selection(
    connections: &SharedConnectionMap,
    target_connection_id: &str,
    actor_id: &str,
    device_id: &str,
    kind: ContextKind,
) -> Result<ReadContextOutput, AgentError> {
    let release = matches!(
        &kind,
        ContextKind::TerminalOutputSelection(
            desk_agent_protocol::computer_use::TerminalOutputSelection::Release { .. }
        )
    );
    let (adapter, capability, reason, operation) =
        if matches!(kind, ContextKind::TerminalOutputSelection(_)) {
            (
                "agent-terminal-selection",
                Capability::TerminalOutputRead,
                "Update owner terminal selection without reading output",
                "terminal output selection",
            )
        } else {
            (
                "agent-directory-selection",
                Capability::FileMetadataRead,
                "Resolve owner directory candidate without listing contents",
                "directory resolution",
            )
        };
    let fail = || {
        error(
            AgentErrorKind::InvalidInput,
            format!("Invalid {operation} receipt"),
            false,
            true,
        )
    };
    let request_id = uuid::Uuid::new_v4().to_string();
    let expiry = desk_agent_data_store::datetime::utc_now()
        + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_secs(30));
    let envelope = AgentEnvelope {
        protocol_version: ProtocolVersion::default(),
        request_id: RequestId(request_id.clone()),
        parent_task_id: None,
        target: TargetRef {
            device_id: device_id.into(),
            session_id: None,
            worker_id: None,
        },
        actor: ActorRef {
            actor_type: ActorType::User,
            actor_id: actor_id.into(),
        },
        caller: CallerRef {
            caller_type: CallerType::Human,
            model_provider: None,
            model_name: None,
            adapter: Some(adapter.into()),
        },
        scope: AgentScope {
            granted: vec![capability],
            expires_at: Some(expiry.to_rfc3339()),
            policy_name: Some(adapter.into()),
        },
        operation: AgentOperation {
            risk_hint: None,
            input: OperationInput::ReadContext(ReadContextInput { kind }),
        },
        audit: AuditMeta {
            approval_id: None,
            reason: Some(reason.into()),
        },
    }
    .try_into()
    .map_err(|_| fail())?;
    let request = RemoteToolRequest {
        request_id: request_id.clone(),
        tool_call_id: request_id.clone(),
        envelope,
    };
    let target = require_connected_target_version(
        connections,
        target_connection_id,
        TargetVersionGate::RemoteTool,
    )
    .await?;
    let pending = global_remote_tool_pending();
    let (tx, rx) = oneshot::channel();
    if !pending.register(request_id.clone(), target_connection_id.into(), tx) {
        return Err(fail());
    }
    let result = async {
        let frame =
            SignalingModel::new_request(SignalingType::InvokeRemoteTool, None, Some(&request))
                .map_err(|_| fail())?;
        let text = serde_json::to_string(&frame).map_err(|_| fail())?;
        target.session.write().await.text(text).await.map_err(|_| {
            error(
                AgentErrorKind::TransportError,
                format!("The {operation} could not be sent"),
                true,
                true,
            )
        })?;
        let wait = Duration::from_secs(if release { 2 } else { 30 });
        let output = tokio::time::timeout(wait, rx)
            .await
            .map_err(|_| {
                error(
                    AgentErrorKind::Timeout,
                    desk_diagnose_core::device_privacy_prompt::remote_wait_timeout(
                        desk_diagnose_core::device_privacy_prompt::Waiter::Device,
                        operation,
                        wait,
                    ),
                    true,
                    true,
                )
            })?
            .map_err(|_| {
                error(
                    AgentErrorKind::TransportError,
                    format!("The {operation} disconnected"),
                    true,
                    true,
                )
            })??;
        match output.outcome {
            AgentOutcome::Ok(OperationOutput::ReadContext(output)) => Ok(output),
            AgentOutcome::Err(error) => Err(error),
            _ => Err(fail()),
        }
    }
    .await;
    pending.cancel(&request_id);
    result
}
