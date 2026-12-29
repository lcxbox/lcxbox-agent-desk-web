//! Bounded host-to-edge staging channel for oversized `ComputerAction` binary payloads.

use crate::model::{
    auth_context::AuthKind,
    connection::{ConnectionState, SharedConnectionMap},
    signal::{RemoteDeskTypeEnum, SignalingModel, SignalingType},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use desk_agent_protocol::{
    AgentScope, Capability, RiskLevel,
    authz::{
        AUTHORIZATION_BLOCK_VERSION, AuthorizationBlock, AuthorizedControlPayload, AuthzActor,
        AuthzDevice, ExecAdmissionPolicy,
    },
    computer_use::{
        ComputerActionPayloadStaged, MAX_STAGED_ACTION_CHUNK_RAW_BYTES,
        MAX_STAGED_ACTION_PAYLOAD_BYTES, StageComputerActionPayload, skill_bundle_sha256,
    },
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::oneshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagePayloadError {
    Offline,
    Timeout,
    InvalidRequest,
    Capacity,
    Rejected,
}

struct PendingChunk {
    connection_id: String,
    work_id: String,
    action_request_id: String,
    execution_generation: String,
    payload_sha256: String,
    chunk_index: u32,
    total_chunks: u32,
    sender: oneshot::Sender<Result<ComputerActionPayloadStaged, StagePayloadError>>,
}

#[derive(Default)]
pub struct StagedPayloadHub {
    pending: Mutex<HashMap<String, PendingChunk>>,
}

pub fn global_hub() -> Arc<StagedPayloadHub> {
    static HUB: OnceLock<Arc<StagedPayloadHub>> = OnceLock::new();
    HUB.get_or_init(|| Arc::new(StagedPayloadHub::default()))
        .clone()
}

struct Registration {
    hub: Arc<StagedPayloadHub>,
    id: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.hub.pending.lock().unwrap().remove(&self.id);
    }
}

impl StagedPayloadHub {
    fn register(
        self: &Arc<Self>,
        connection_id: &str,
        chunk: &StageComputerActionPayload,
    ) -> Result<
        (
            Registration,
            oneshot::Receiver<Result<ComputerActionPayloadStaged, StagePayloadError>>,
        ),
        StagePayloadError,
    > {
        let mut pending = self.pending.lock().unwrap();
        if pending.len() >= 256 {
            return Err(StagePayloadError::Capacity);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        pending.insert(
            id.clone(),
            PendingChunk {
                connection_id: connection_id.to_owned(),
                work_id: chunk.work_id.clone(),
                action_request_id: chunk.action_request_id.clone(),
                execution_generation: chunk.execution_generation.clone(),
                payload_sha256: chunk.payload_sha256.clone(),
                chunk_index: chunk.chunk_index,
                total_chunks: chunk.total_chunks,
                sender,
            },
        );
        Ok((
            Registration {
                hub: self.clone(),
                id,
            },
            receiver,
        ))
    }

    pub fn on_payload_staged(&self, source: &ConnectionState, model: &SignalingModel) {
        if source.auth_context.auth_kind != AuthKind::TokenAuth
            || source.auth_context.remote_desk_type != RemoteDeskTypeEnum::Server
            || source.model.peer.remote_desk_type != RemoteDeskTypeEnum::Server
        {
            return;
        }
        self.handle_frame(&source.model.connection_id, model);
    }

    fn handle_frame(&self, connection_id: &str, model: &SignalingModel) {
        if model.signaling_type != SignalingType::ComputerActionPayloadStaged
            || model.to_connection_id.is_some()
        {
            return;
        }
        if model
            .response_state
            .as_ref()
            .is_some_and(|state| state.error_code != 0)
        {
            self.fail(
                connection_id,
                &model.request_id,
                StagePayloadError::Rejected,
            );
            return;
        }
        let Ok(ack) = model.get_data::<ComputerActionPayloadStaged>() else {
            return;
        };
        self.complete(connection_id, &model.request_id, ack);
    }

    fn fail(&self, connection_id: &str, request_id: &str, error: StagePayloadError) {
        let mut pending = self.pending.lock().unwrap();
        if pending
            .get(request_id)
            .is_none_or(|entry| entry.connection_id != connection_id)
        {
            return;
        }
        if let Some(entry) = pending.remove(request_id) {
            let _ = entry.sender.send(Err(error));
        }
    }

    fn complete(&self, connection_id: &str, request_id: &str, ack: ComputerActionPayloadStaged) {
        let mut pending = self.pending.lock().unwrap();
        let matches = pending.get(request_id).is_some_and(|entry| {
            entry.connection_id == connection_id
                && entry.work_id == ack.work_id
                && entry.action_request_id == ack.action_request_id
                && entry.execution_generation == ack.execution_generation
                && entry.payload_sha256 == ack.payload_sha256
                && entry.chunk_index == ack.chunk_index
                && entry.total_chunks == ack.total_chunks
        });
        if !matches {
            return;
        }
        if let Some(entry) = pending.remove(request_id) {
            let _ = entry.sender.send(Ok(ack));
        }
    }
}

pub struct StageBundleRequest<'a> {
    pub connection_id: &'a str,
    pub actor_user_id: Option<i32>,
    pub device_id: Option<i32>,
    pub session_id: &'a str,
    pub audience: &'a str,
    pub issuer: &'a str,
    pub capability_id: &'a str,
    pub work_id: &'a str,
    pub action_request_id: &'a str,
    pub execution_generation: &'a str,
    pub payload_sha256: &'a str,
    pub payload_bytes: &'a [u8],
}

/// Chunk and stage an authorized skill bundle onto the target host connection, awaiting
/// per-chunk `ComputerActionPayloadStaged` acknowledgments before `DispatchComputerAction`.
pub async fn stage_bundle_authorized(
    connections: &SharedConnectionMap,
    req: StageBundleRequest<'_>,
) -> Result<(), StagePayloadError> {
    if req.payload_bytes.is_empty()
        || req.payload_bytes.len() > MAX_STAGED_ACTION_PAYLOAD_BYTES
        || req.audience.is_empty()
        || req.session_id.is_empty()
        || req.capability_id.is_empty()
        || skill_bundle_sha256(req.payload_bytes) != req.payload_sha256
    {
        return Err(StagePayloadError::InvalidRequest);
    }
    let target = connections
        .read()
        .await
        .get(req.connection_id)
        .cloned()
        .ok_or(StagePayloadError::Offline)?;
    if target.lifecycle.is_retired()
        || target.auth_context.auth_kind != AuthKind::TokenAuth
        || target.auth_context.remote_desk_type != RemoteDeskTypeEnum::Server
        || req
            .device_id
            .is_some_and(|id| target.auth_context.bound_device_id != Some(id))
        || target.client_id.as_deref() != Some(req.audience)
    {
        return Err(StagePayloadError::Offline);
    }

    let chunks: Vec<&[u8]> = req
        .payload_bytes
        .chunks(MAX_STAGED_ACTION_CHUNK_RAW_BYTES)
        .collect();
    let total_chunks =
        u32::try_from(chunks.len()).map_err(|_| StagePayloadError::InvalidRequest)?;
    let total_bytes = req.payload_bytes.len() as u64;

    for (idx, chunk) in chunks.into_iter().enumerate() {
        if connections
            .read()
            .await
            .get(req.connection_id)
            .is_none_or(|conn| conn.lifecycle.is_retired())
        {
            return Err(StagePayloadError::Offline);
        }
        let chunk_index = u32::try_from(idx).map_err(|_| StagePayloadError::InvalidRequest)?;
        let payload = StageComputerActionPayload {
            work_id: req.work_id.to_owned(),
            action_request_id: req.action_request_id.to_owned(),
            execution_generation: req.execution_generation.to_owned(),
            payload_sha256: req.payload_sha256.to_owned(),
            total_bytes,
            chunk_index,
            total_chunks,
            chunk_b64: BASE64_STANDARD.encode(chunk),
        };
        if payload.validate().is_err() {
            return Err(StagePayloadError::InvalidRequest);
        }
        let (registration, receiver) = global_hub().register(req.connection_id, &payload)?;
        let expires = desk_utils::datetime::rfc3339(
            jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30),
        );
        let wrapper = AuthorizedControlPayload {
            inner: payload,
            authz: AuthorizationBlock {
                snapshot_input: None,
                file_recovery_registration: None,
                version: AUTHORIZATION_BLOCK_VERSION,
                scope: AgentScope {
                    granted: vec![Capability::SkillMaterializeBundleConfirmed],
                    expires_at: None,
                    policy_name: Some("skill-bundle-staging".into()),
                },
                orchestrator_grants: vec![req.capability_id.to_owned()],
                max_risk: RiskLevel::Medium,
                exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
                actor: AuthzActor {
                    user_id: req.actor_user_id,
                },
                device: AuthzDevice {
                    device_id: req.device_id,
                },
                request_id: registration.id.clone(),
                session_id: Some(req.session_id.to_owned()),
                expires_at: Some(expires),
                issuer: req.issuer.to_owned(),
                audience: req.audience.to_owned(),
                signature: None,
            },
        };
        let frame = SignalingModel::new(
            &registration.id,
            SignalingType::StageComputerActionPayload,
            None,
            None,
            Some(serde_json::to_value(wrapper).map_err(|_| StagePayloadError::InvalidRequest)?),
            None,
        );
        let text = serde_json::to_string(&frame).map_err(|_| StagePayloadError::InvalidRequest)?;
        tokio::time::timeout(Duration::from_secs(5), async {
            target.session.write().await.text(text).await
        })
        .await
        .map_err(|_| StagePayloadError::Timeout)?
        .map_err(|_| StagePayloadError::Offline)?;

        let ack = tokio::time::timeout(Duration::from_secs(15), receiver)
            .await
            .map_err(|_| StagePayloadError::Timeout)?
            .map_err(|_| StagePayloadError::Offline)??;
        let expect_ready = chunk_index + 1 == total_chunks;
        if ack.ready != expect_ready {
            return Err(StagePayloadError::Rejected);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::signal::SignalingResponseState;

    fn sample_chunk(chunk_index: u32, total_chunks: u32) -> StageComputerActionPayload {
        StageComputerActionPayload {
            work_id: "w1".into(),
            action_request_id: "req1".into(),
            execution_generation: "gen1".into(),
            payload_sha256: "a".repeat(64),
            total_bytes: 512,
            chunk_index,
            total_chunks,
            chunk_b64: BASE64_STANDARD.encode(b"payload"),
        }
    }

    fn ack_frame(
        request_id: &str,
        ack: &ComputerActionPayloadStaged,
        error_code: u32,
    ) -> SignalingModel {
        let mut frame = SignalingModel::new(
            request_id,
            SignalingType::ComputerActionPayloadStaged,
            None,
            None,
            Some(serde_json::to_value(ack).unwrap()),
            None,
        );
        if error_code != 0 {
            frame.response_state = Some(SignalingResponseState {
                error_code: error_code as i32,
                message: Some("rejected".into()),
            });
        }
        frame
    }

    #[test]
    fn hub_rejects_mismatched_connection_or_generation_fails_fast_on_error_and_delivers_exact_match()
     {
        let hub = Arc::new(StagedPayloadHub::default());
        let (reg, mut rx) = hub.register("conn-a", &sample_chunk(0, 1)).unwrap();
        let req_id = reg.id.clone();

        let ack = ComputerActionPayloadStaged {
            work_id: "w1".into(),
            action_request_id: "req1".into(),
            execution_generation: "gen1".into(),
            payload_sha256: "a".repeat(64),
            chunk_index: 0,
            total_chunks: 1,
            ready: true,
        };
        let frame = ack_frame(&req_id, &ack, 0);

        // Wrong connection cannot complete the pending chunk.
        hub.handle_frame("conn-b", &frame);
        assert!(rx.try_recv().is_err());

        // Mismatched generation from the right connection cannot complete it either.
        let bad_gen_ack = ComputerActionPayloadStaged {
            execution_generation: "gen-other".into(),
            ..ack.clone()
        };
        hub.handle_frame("conn-a", &ack_frame(&req_id, &bad_gen_ack, 0));
        assert!(rx.try_recv().is_err());

        // Exact match completes the waiter.
        hub.handle_frame("conn-a", &frame);
        assert_eq!(rx.try_recv().unwrap().unwrap(), ack);

        // Non-zero error_code fails fast instead of waiting for timeout.
        let (reg2, mut rx2) = hub.register("conn-a", &sample_chunk(0, 2)).unwrap();
        let err_frame = ack_frame(
            &reg2.id,
            &ComputerActionPayloadStaged {
                chunk_index: 0,
                total_chunks: 2,
                ready: false,
                ..ack
            },
            1,
        );
        hub.handle_frame("conn-a", &err_frame);
        assert_eq!(rx2.try_recv().unwrap(), Err(StagePayloadError::Rejected));
    }
}
