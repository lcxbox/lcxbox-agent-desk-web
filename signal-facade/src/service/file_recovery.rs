//! Node-local private response channel. Manager routes HTTP to the socket-owning node.
use crate::{
    model::{
        auth_context::AuthKind,
        connection::{ConnectionState, SharedConnectionMap},
        signal::{RemoteDeskTypeEnum, SignalingModel, SignalingType},
    },
    service::FileRecoveryObserver,
};
use desk_agent_protocol::{
    AgentScope, RiskLevel,
    authz::{
        AUTHORIZATION_BLOCK_VERSION, AuthorizationBlock, AuthorizedControlPayload, AuthzActor,
        AuthzDevice, ExecAdmissionPolicy,
    },
    file_recovery::*,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::oneshot;

#[derive(Debug, Clone, Copy)]
pub enum RecoveryRequestError {
    Offline,
    Timeout,
    InvalidRequest,
    Capacity,
    InvalidReply,
}
impl RecoveryRequestError {
    /// The stable reason shown for a request that did not get a device answer.
    pub fn reason(self) -> FileRecoveryFailure {
        match self {
            Self::Offline | Self::Timeout => FileRecoveryFailure::WorkerUnavailable,
            Self::Capacity => FileRecoveryFailure::Busy,
            Self::InvalidRequest => FileRecoveryFailure::InvalidRequest,
            Self::InvalidReply => FileRecoveryFailure::StorageUnavailable,
        }
    }
}
struct Pending {
    connection: String,
    /// The command whose result completes this request.
    command: FileRecoveryCommand,
    sender: oneshot::Sender<FileRecoveryReply>,
}

/// Whether `outcome` is the result of `command`: its own result variant (a
/// diff of the same entry), or a refusal.
pub fn request_type(command: &FileRecoveryCommand) -> SignalingType {
    match command {
        FileRecoveryCommand::InputSnapshot { phase, .. } => match phase {
            SnapshotPhase::Prepare => SignalingType::PrepareInputSnapshot,
            SnapshotPhase::Seal => SignalingType::SealInputSnapshot,
            SnapshotPhase::Query => SignalingType::QueryInputSnapshot,
        },
        _ => SignalingType::ManageFileRecovery,
    }
}

pub fn worker_reply_type(phase: Option<SnapshotPhase>) -> SignalingType {
    match phase {
        Some(SnapshotPhase::Prepare) => SignalingType::InputSnapshotPrepared,
        Some(SnapshotPhase::Seal) => SignalingType::InputSnapshotSealed,
        Some(SnapshotPhase::Query) => SignalingType::InputSnapshotQueried,
        None => SignalingType::FileRecoveryManaged,
    }
}

pub fn reply_type(request: SignalingType) -> SignalingType {
    super::contracts::response_type_for_request(request).expect("recovery request")
}
fn answers(command: &FileRecoveryCommand, outcome: &FileRecoveryOutcome) -> bool {
    use FileRecoveryCommand as C;
    use FileRecoveryOutcome as O;
    match (command, outcome) {
        (
            C::InputSnapshot { operation_id, .. },
            O::InputSnapshot {
                operation_id: id, ..
            },
        ) => operation_id == id,
        (_, O::Unavailable { .. })
        | (C::Query { .. }, O::Page { .. })
        | (C::SetPolicy { .. }, O::Policy { .. })
        | (C::RetryCleanup | C::ConfirmClock { .. } | C::Discard { .. }, O::Cleanup { .. })
        | (C::DeleteConversation { .. }, O::Deleted { .. })
        | (C::Export { .. }, O::ExportChunk { .. })
        | (C::QueryEntries { .. }, O::Entries { .. }) => true,
        (C::DiffEntry { entry, .. }, O::EntryDiff { diff }) => diff.entry == *entry,
        _ => false,
    }
}
#[derive(Default)]
pub struct FileRecoveryHub {
    pending: Mutex<HashMap<String, Pending>>,
}
pub fn global_hub() -> Arc<FileRecoveryHub> {
    static HUB: OnceLock<Arc<FileRecoveryHub>> = OnceLock::new();
    HUB.get_or_init(|| Arc::new(FileRecoveryHub::default()))
        .clone()
}
struct Registration {
    hub: Arc<FileRecoveryHub>,
    id: String,
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.hub.pending.lock().unwrap().remove(&self.id);
    }
}
impl FileRecoveryHub {
    fn register(
        self: &Arc<Self>,
        connection: &str,
        command: FileRecoveryCommand,
    ) -> Result<(Registration, oneshot::Receiver<FileRecoveryReply>), RecoveryRequestError> {
        let mut pending = self.pending.lock().unwrap();
        if pending.len() >= 256 {
            return Err(RecoveryRequestError::Capacity);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        pending.insert(
            id.clone(),
            Pending {
                connection: connection.into(),
                command,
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
    /// Complete the request `id` sent on `connection` with its result. A
    /// reply of another type or for another entry leaves it waiting.
    #[cfg(test)]
    fn complete(&self, connection: &str, id: &str, reply: FileRecoveryReply) {
        self.complete_as(connection, id, SignalingType::FileRecoveryManaged, reply);
    }
    fn complete_as(
        &self,
        connection: &str,
        id: &str,
        kind: SignalingType,
        reply: FileRecoveryReply,
    ) {
        let mut pending = self.pending.lock().unwrap();
        if pending.get(id).is_none_or(|p| {
            p.connection != connection
                || reply_type(request_type(&p.command)) != kind
                || !answers(&p.command, &reply.outcome)
        }) {
            return;
        }
        if let Some(p) = pending.remove(id) {
            let _ = p.sender.send(reply);
        }
    }
}
/// The device reply a `FileRecoveryManaged` frame carries, if its shape and
/// size are within the protocol bounds.
fn bounded_reply(model: &SignalingModel) -> Option<FileRecoveryReply> {
    if !matches!(
        model.signaling_type,
        SignalingType::InputSnapshotPrepared
            | SignalingType::InputSnapshotSealed
            | SignalingType::InputSnapshotQueried
            | SignalingType::FileRecoveryManaged
    ) || model.to_connection_id.is_some()
        || model
            .response_state
            .as_ref()
            .is_some_and(|s| s.error_code != 0)
    {
        return None;
    }
    let reply = if model.signaling_type == SignalingType::FileRecoveryManaged {
        model.get_data::<FileRecoveryReply>().ok()?
    } else if let Ok(report) = model.get_data::<SnapshotReport>() {
        report.into()
    } else {
        let failure = model.get_data::<FileRecoveryReply>().ok()?;
        if !matches!(failure.outcome, FileRecoveryOutcome::Unavailable { .. }) {
            return None;
        }
        failure
    };
    if reply.authority.len() != 64 || reply.os_user.len() > 128 {
        return None;
    }
    match &reply.outcome {
        FileRecoveryOutcome::ExportChunk { data_base64, .. } if data_base64.len() > 900_000 => {
            return None;
        }
        FileRecoveryOutcome::Page { page } if page.records.len() > 100 => return None,
        FileRecoveryOutcome::Entries { page } if page.entries.len() > MAX_ENTRY_PAGE => {
            return None;
        }
        FileRecoveryOutcome::EntryDiff {
            diff:
                FileRecoveryEntryDiffDto {
                    result: FileRecoveryDiffResult::Hunks { hunks },
                    ..
                },
        } if hunks.iter().map(|hunk| hunk.lines.len()).sum::<usize>() > MAX_ENTRY_DIFF_LINES => {
            return None;
        }
        FileRecoveryOutcome::Unavailable { reason } => {
            log::warn!("File recovery device request unavailable: {:?}", reason);
        }
        _ => (),
    }
    Some(reply)
}
impl FileRecoveryObserver for FileRecoveryHub {
    fn on_file_recovery_reply<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if source.auth_context.auth_kind != AuthKind::TokenAuth
                || source.auth_context.remote_desk_type != RemoteDeskTypeEnum::Server
                || source.model.peer.remote_desk_type != RemoteDeskTypeEnum::Server
            {
                return;
            }
            if let Some(reply) = bounded_reply(model) {
                self.complete_as(
                    &source.model.connection_id,
                    &model.request_id,
                    model.signaling_type,
                    reply,
                );
            }
        })
    }
}

/// Caller has already checked current device ownership and (for exports) that
/// the conversation is not deleted. No model or browser can provide `owner`.
pub async fn request_authorized(
    connections: &SharedConnectionMap,
    connection_id: &str,
    owner: i32,
    device_id: Option<i32>,
    request: FileRecoveryRequest,
) -> Result<FileRecoveryReply, RecoveryRequestError> {
    if owner <= 0
        || request.command.validate().is_err()
        || request
            .expected_os_user
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 128 || id.chars().any(char::is_control))
        || request
            .expected_authority
            .as_deref()
            .is_some_and(|s| s.len() != 64)
    {
        return Err(RecoveryRequestError::InvalidRequest);
    }
    let target = connections
        .read()
        .await
        .get(connection_id)
        .cloned()
        .ok_or(RecoveryRequestError::Offline)?;
    if target.lifecycle.is_retired()
        || target.auth_context.auth_kind != AuthKind::TokenAuth
        || target.auth_context.remote_desk_type != RemoteDeskTypeEnum::Server
        || device_id.is_some_and(|id| target.auth_context.bound_device_id != Some(id))
    {
        return Err(RecoveryRequestError::Offline);
    }
    let audience = target
        .client_id
        .as_deref()
        .filter(|v| !v.is_empty())
        .ok_or(RecoveryRequestError::Offline)?;
    let (registration, receiver) = global_hub().register(connection_id, request.command.clone())?;
    let expires =
        desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30));
    let expected_authority = request.expected_authority.clone();
    let expected_os_user = request.expected_os_user.clone();
    let kind = request_type(&request.command);
    let wrapper = AuthorizedControlPayload {
        inner: request,
        authz: AuthorizationBlock {
            snapshot_input: None,
            file_recovery_registration: None,
            version: AUTHORIZATION_BLOCK_VERSION,
            scope: AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: Some("owner-file-recovery".into()),
            },
            orchestrator_grants: vec![MANAGEMENT_GRANT.into()],
            max_risk: RiskLevel::Low,
            exec_admission_policy: ExecAdmissionPolicy::TemplateOnly,
            actor: AuthzActor {
                user_id: Some(owner),
            },
            device: AuthzDevice { device_id },
            request_id: registration.id.clone(),
            session_id: None,
            expires_at: Some(expires),
            issuer: "owner-file-recovery".into(),
            audience: audience.into(),
            signature: None,
        },
    };
    let data = if let FileRecoveryCommand::InputSnapshot {
        conversation_id,
        seq,
        epoch,
        operation_id,
        native_operations,
        phase,
    } = wrapper.inner.command
    {
        let inner = SnapshotProbe {
            authority: wrapper
                .inner
                .expected_authority
                .ok_or(RecoveryRequestError::InvalidRequest)?,
            os_user: wrapper
                .inner
                .expected_os_user
                .ok_or(RecoveryRequestError::InvalidRequest)?,
            conversation_id,
            seq,
            epoch,
            operation_id,
            native_operations,
            phase,
        };
        serde_json::to_value(AuthorizedControlPayload {
            inner,
            authz: wrapper.authz,
        })
    } else {
        serde_json::to_value(wrapper)
    }
    .map_err(|_| RecoveryRequestError::InvalidRequest)?;
    let frame = SignalingModel::new(&registration.id, kind, None, None, Some(data), None);
    let body = serde_json::to_string(&frame).map_err(|_| RecoveryRequestError::InvalidRequest)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        target.session.write().await.text(body).await
    })
    .await
    .map_err(|_| RecoveryRequestError::Timeout)?
    .map_err(|_| RecoveryRequestError::Offline)?;
    let reply = tokio::time::timeout(Duration::from_secs(25), receiver)
        .await
        .map_err(|_| RecoveryRequestError::Timeout)?
        .map_err(|_| RecoveryRequestError::InvalidReply)?;
    if connections
        .read()
        .await
        .get(connection_id)
        .is_none_or(|conn| conn.lifecycle.is_retired())
    {
        return Err(RecoveryRequestError::Offline);
    }
    if !reply_matches_request(
        expected_authority.as_deref(),
        expected_os_user.as_deref(),
        &reply,
    ) {
        return Err(RecoveryRequestError::InvalidReply);
    }
    Ok(reply)
}

/// Whether a device reply answers the identity the request was bound to. A
/// refusal carries no record, path or content, and the daemon may make it
/// before any user's storage was opened (remote access locked, the worker
/// gone), naming no OS user; it is returned as the answer. Every result
/// carrying material must name the expected authority and user.
fn reply_matches_request(
    expected_authority: Option<&str>,
    expected_os_user: Option<&str>,
    reply: &FileRecoveryReply,
) -> bool {
    match &reply.outcome {
        FileRecoveryOutcome::Unavailable { .. } => true,
        _ => {
            expected_authority.is_none_or(|id| id == reply.authority)
                && expected_os_user.is_none_or(|id| id == reply.os_user)
        }
    }
}

/// Why an export could not start or stopped.
#[derive(Debug)]
pub enum ExportError {
    Request(RecoveryRequestError),
    /// The device reported a typed failure for the first chunk.
    Unavailable(FileRecoveryFailure),
    /// The owner or conversation check failed, or chunks disagreed.
    Rejected,
}

/// One validated chunk.
struct Chunk {
    revision: u64,
    total: u64,
    offset: u64,
    bytes: Vec<u8>,
}

fn chunk(reply: FileRecoveryReply, offset: u64) -> Result<Chunk, ExportError> {
    use base64::Engine as _;
    let (revision, total, at, data) = match reply.outcome {
        FileRecoveryOutcome::ExportChunk {
            package_revision,
            total_size,
            offset,
            data_base64,
        } => (package_revision, total_size, offset, data_base64),
        FileRecoveryOutcome::Unavailable { reason } => {
            return Err(ExportError::Unavailable(reason));
        }
        _ => return Err(ExportError::Rejected),
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| ExportError::Rejected)?;
    let end = offset.checked_add(bytes.len() as u64);
    if at != offset
        || total > MAX_EXPORT_PACKAGE_BYTES
        || bytes.len() > MAX_EXPORT_CHUNK_BYTES
        || end.is_none_or(|end| end > total)
        || (bytes.is_empty() && offset < total)
    {
        return Err(ExportError::Rejected);
    }
    Ok(Chunk {
        revision,
        total,
        offset,
        bytes,
    })
}

/// Fetches the chunk at an offset from the device.
pub type FetchChunk = Box<
    dyn Fn(
            u64,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<FileRecoveryReply, RecoveryRequestError>>
                    + Send,
            >,
        > + Send
        + Sync,
>;
/// Whether the requester still owns the device and the conversation still
/// exists; checked after every chunk.
pub type StillAllowed = Box<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync,
>;

/// A started export: its size and a stream of the remaining bytes.
pub struct ExportStream {
    pub total_size: u64,
    pub body: std::pin::Pin<
        Box<dyn futures_util::Stream<Item = Result<bytes::Bytes, ExportError>> + Send>,
    >,
}

/// Fetches and checks the first chunk before any response starts, so a
/// deleted conversation or an offline device still returns a typed failure.
/// Every later chunk is checked again and must keep the first chunk's
/// revision and size at the next offset; otherwise the stream ends with an
/// error and the client sees an incomplete download.
pub async fn start_export(
    fetch: FetchChunk,
    allowed: StillAllowed,
) -> Result<ExportStream, ExportError> {
    let first = fetch(0).await.map_err(ExportError::Request);
    if !allowed().await {
        return Err(ExportError::Rejected);
    }
    let first = chunk(first?, 0)?;
    let (revision, total_size) = (first.revision, first.total);
    let state = (Some(first), 0_u64, fetch, allowed);
    let body =
        futures_util::stream::unfold(state, move |(pending, next, fetch, allowed)| async move {
            if let Some(chunk) = pending {
                let next = chunk.offset + chunk.bytes.len() as u64;
                return Some((
                    Ok(bytes::Bytes::from(chunk.bytes)),
                    (None, next, fetch, allowed),
                ));
            }
            if next >= total_size {
                return None;
            }
            let reply = fetch(next).await;
            let checked = match reply {
                Ok(reply) if allowed().await => chunk(reply, next),
                Ok(_) => Err(ExportError::Rejected),
                Err(error) => Err(ExportError::Request(error)),
            };
            match checked {
                Ok(chunk) if chunk.revision == revision && chunk.total == total_size => {
                    let after = next + chunk.bytes.len() as u64;
                    Some((
                        Ok(bytes::Bytes::from(chunk.bytes)),
                        (None, after, fetch, allowed),
                    ))
                }
                Ok(_) | Err(_) => {
                    Some((Err(ExportError::Rejected), (None, u64::MAX, fetch, allowed)))
                }
            }
        });
    Ok(ExportStream {
        total_size,
        body: Box::pin(body),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    fn reply(revision: u64, total: u64, offset: u64, data: &[u8]) -> FileRecoveryReply {
        use base64::Engine as _;
        FileRecoveryReply {
            authority: "a".repeat(64),
            os_user: "501".into(),
            outcome: FileRecoveryOutcome::ExportChunk {
                package_revision: revision,
                total_size: total,
                offset,
                data_base64: base64::engine::general_purpose::STANDARD.encode(data),
            },
        }
    }

    /// A device with a 10-byte package served 4 bytes at a time; the package
    /// revision changes when the read at `change_at` happens.
    fn device(change_at: Option<u64>) -> FetchChunk {
        let package = b"0123456789".to_vec();
        Box::new(move |offset| {
            let package = package.clone();
            Box::pin(async move {
                let end = (offset as usize + 4).min(package.len());
                let revision = if change_at.is_some_and(|at| offset >= at) {
                    2
                } else {
                    1
                };
                Ok(reply(revision, 10, offset, &package[offset as usize..end]))
            })
        })
    }

    fn allowed_while(limit: usize) -> StillAllowed {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Box::new(move || {
            let calls = calls.clone();
            Box::pin(async move { calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < limit })
        })
    }

    async fn collect(stream: ExportStream) -> (Vec<u8>, bool) {
        let mut body = stream.body;
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next().await {
            match chunk {
                Ok(chunk) => bytes.extend_from_slice(&chunk),
                Err(_) => return (bytes, false),
            }
        }
        (bytes, true)
    }

    #[tokio::test]
    async fn chunks_stream_in_order_and_stop_when_anything_changes() {
        let stream = start_export(device(None), allowed_while(usize::MAX))
            .await
            .unwrap();
        assert_eq!(stream.total_size, 10);
        assert_eq!(collect(stream).await, (b"0123456789".to_vec(), true));
        // A revision change between chunks ends the download incomplete.
        let stream = start_export(device(Some(4)), allowed_while(usize::MAX))
            .await
            .unwrap();
        assert_eq!(collect(stream).await, (b"0123".to_vec(), false));
        // So does a deleted conversation or a changed owner.
        let stream = start_export(device(None), allowed_while(2)).await.unwrap();
        assert_eq!(collect(stream).await, (b"01234567".to_vec(), false));
        // A failed check before the first chunk is a typed failure, no stream.
        assert!(matches!(
            start_export(device(None), allowed_while(0)).await,
            Err(ExportError::Rejected)
        ));
    }

    #[tokio::test]
    async fn the_first_chunk_reports_device_failures_and_rejects_bad_chunks() {
        let unavailable: FetchChunk = Box::new(|_| {
            Box::pin(async {
                Ok(FileRecoveryReply {
                    authority: "a".repeat(64),
                    os_user: "501".into(),
                    outcome: FileRecoveryOutcome::Unavailable {
                        reason: FileRecoveryFailure::MaterialExpired,
                    },
                })
            })
        });
        assert!(matches!(
            start_export(unavailable, allowed_while(usize::MAX)).await,
            Err(ExportError::Unavailable(
                FileRecoveryFailure::MaterialExpired
            ))
        ));
        for bad in [
            reply(1, 10, 4, b"0123"),
            reply(1, 2, 0, b"0123"),
            reply(1, MAX_EXPORT_PACKAGE_BYTES + 1, 0, b"0"),
        ] {
            let fetch: FetchChunk = Box::new(move |_| {
                let bad = bad.clone();
                Box::pin(async move { Ok(bad) })
            });
            assert!(matches!(
                start_export(fetch, allowed_while(usize::MAX)).await,
                Err(ExportError::Rejected)
            ));
        }
    }

    #[test]
    fn material_must_answer_the_bound_identity_and_a_refusal_never_has_to() {
        let authority = "a".repeat(64);
        let reply = |authority: &str, os_user: &str, outcome| FileRecoveryReply {
            authority: authority.into(),
            os_user: os_user.into(),
            outcome,
        };
        let unavailable = |reason| FileRecoveryOutcome::Unavailable { reason };
        let bound = (Some(authority.as_str()), Some("501"));
        let matches = |reply: &FileRecoveryReply| reply_matches_request(bound.0, bound.1, reply);

        for result in [
            FileRecoveryOutcome::Deleted { complete: true },
            entries(),
            entry_diff(0, 1),
        ] {
            assert!(matches(&reply(&authority, "501", result.clone())));
            // Material must name the bound user and authority.
            assert!(!matches(&reply(&authority, "502", result.clone())));
            assert!(!matches(&reply(&authority, "", result.clone())));
            assert!(!matches(&reply(&"b".repeat(64), "501", result)));
        }
        // A refusal carries no material: one the daemon made before finding a
        // worker names no user, and any refusal is returned as it is.
        for reason in [
            FileRecoveryFailure::Unauthorized,
            FileRecoveryFailure::WorkerUnavailable,
            FileRecoveryFailure::IdentityChanged,
        ] {
            assert!(matches(&reply(&authority, "", unavailable(reason))));
            assert!(matches(&reply(&"b".repeat(64), "", unavailable(reason))));
            assert!(matches(&reply(&authority, "502", unavailable(reason))));
        }
    }

    fn entries() -> FileRecoveryOutcome {
        FileRecoveryOutcome::Entries {
            page: FileRecoveryEntryPageDto {
                entries: Vec::new(),
                next_offset: None,
                root_paths: Vec::new(),
                record_state: "succeeded".into(),
            },
        }
    }
    fn entry_diff(entry: u32, lines: usize) -> FileRecoveryOutcome {
        FileRecoveryOutcome::EntryDiff {
            diff: FileRecoveryEntryDiffDto {
                entry,
                root: 0,
                path: "notes.txt".into(),
                change: FileRecoveryChangeKind::Modified,
                result: FileRecoveryDiffResult::Hunks {
                    hunks: vec![FileRecoveryDiffHunk {
                        old_start: 1,
                        new_start: 1,
                        lines: vec![
                            FileRecoveryDiffLine {
                                op: FileRecoveryDiffOp::Add,
                                text: "x".into(),
                                ending: FileRecoveryLineEnding::Lf,
                            };
                            lines
                        ],
                    }],
                },
            },
        }
    }
    fn answer(outcome: FileRecoveryOutcome) -> FileRecoveryReply {
        FileRecoveryReply {
            authority: "a".repeat(64),
            os_user: "501".into(),
            outcome,
        }
    }

    #[tokio::test]
    async fn only_the_expected_result_or_a_refusal_completes_a_waiter() {
        let hub = Arc::new(FileRecoveryHub::default());
        let diff_of = |entry| FileRecoveryCommand::DiffEntry {
            recovery_id: "a".repeat(64),
            conversation_id: "conversation".into(),
            entry,
        };
        let (ticket, mut reply) = hub.register("device", diff_of(1)).unwrap();
        // Another type, another entry and a stale id leave it waiting.
        for (id, outcome) in [
            (ticket.id.as_str(), entries()),
            (
                ticket.id.as_str(),
                FileRecoveryOutcome::Deleted { complete: true },
            ),
            (ticket.id.as_str(), entry_diff(0, 1)),
            ("stale", entry_diff(1, 1)),
        ] {
            hub.complete("device", id, answer(outcome));
            assert!(matches!(
                reply.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
        }
        hub.complete("device", &ticket.id, answer(entry_diff(1, 2)));
        let FileRecoveryOutcome::EntryDiff { diff } = reply.await.unwrap().outcome else {
            panic!("entry diff expected")
        };
        assert_eq!(diff.entry, 1);
        // Every command takes its own result, or a refusal.
        let page = || FileRecoveryCommand::QueryEntries {
            recovery_id: "a".repeat(64),
            conversation_id: "conversation".into(),
            offset: 0,
        };
        let (ticket, mut reply) = hub.register("device", page()).unwrap();
        hub.complete("device", &ticket.id, answer(entry_diff(0, 1)));
        assert!(reply.try_recv().is_err());
        hub.complete("device", &ticket.id, answer(entries()));
        assert!(reply.await.is_ok());
        let (ticket, reply) = hub.register("device", page()).unwrap();
        hub.complete(
            "device",
            &ticket.id,
            answer(FileRecoveryOutcome::Unavailable {
                reason: FileRecoveryFailure::Busy,
            }),
        );
        assert!(reply.await.is_ok());
        assert!(hub.pending.lock().unwrap().is_empty());
        for (command, outcome) in [
            (
                FileRecoveryCommand::Query {
                    conversation_id: None,
                    after: None,
                },
                FileRecoveryOutcome::Deleted { complete: true },
            ),
            (
                FileRecoveryCommand::RetryCleanup,
                FileRecoveryOutcome::Policy {
                    policy: FileRecoveryPolicyDto {
                        retention_days: 7,
                        max_bytes: 1,
                    },
                },
            ),
        ] {
            assert!(!answers(&command, &outcome));
        }
        assert!(answers(
            &FileRecoveryCommand::RetryCleanup,
            &FileRecoveryOutcome::Cleanup {
                report: FileRecoveryCleanupDto {
                    pending_files: 0,
                    unknown_outcomes: 0,
                },
            }
        ));
    }

    #[test]
    fn an_entry_diff_over_its_line_bound_is_dropped() {
        let frame = |outcome| {
            SignalingModel::new(
                "request",
                SignalingType::FileRecoveryManaged,
                None,
                None,
                Some(serde_json::to_value(answer(outcome)).unwrap()),
                None,
            )
        };
        assert!(bounded_reply(&frame(entry_diff(0, MAX_ENTRY_DIFF_LINES))).is_some());
        assert!(bounded_reply(&frame(entry_diff(0, MAX_ENTRY_DIFF_LINES + 1))).is_none());
        let too_large = FileRecoveryOutcome::EntryDiff {
            diff: FileRecoveryEntryDiffDto {
                entry: 0,
                root: 0,
                path: "notes.txt".into(),
                change: FileRecoveryChangeKind::Modified,
                result: FileRecoveryDiffResult::TooLarge,
            },
        };
        assert!(bounded_reply(&frame(too_large)).is_some());
    }

    #[tokio::test]
    async fn private_reply_requires_exact_connection_and_cancellation_removes_waiter() {
        let hub = Arc::new(FileRecoveryHub::default());
        let delete = FileRecoveryCommand::DeleteConversation {
            conversation_id: "conversation".into(),
        };
        let (ticket, mut reply) = hub.register("device-connection", delete).unwrap();
        let response = FileRecoveryReply {
            authority: "a".repeat(64),
            os_user: "501".into(),
            outcome: FileRecoveryOutcome::Deleted { complete: true },
        };
        hub.complete("wrong-connection", &ticket.id, response.clone());
        assert!(matches!(
            reply.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        hub.complete("device-connection", &ticket.id, response);
        assert!(reply.await.is_ok());
        assert!(hub.pending.lock().unwrap().is_empty());
        let (ticket, reply) = hub
            .register("device-connection", FileRecoveryCommand::RetryCleanup)
            .unwrap();
        drop(ticket);
        assert!(reply.await.is_err());
        assert!(hub.pending.lock().unwrap().is_empty());
    }
}
