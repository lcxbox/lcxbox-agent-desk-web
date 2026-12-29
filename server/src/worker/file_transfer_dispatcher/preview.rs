use super::*;
use std::io::{Error, ErrorKind, SeekFrom};
use tokio::fs::File;
use tokio::io::AsyncSeekExt;
use tokio::task::AbortHandle;

const MAX_RANGE: usize = 128 * 1024;
const MAX_PENDING: usize = 8;

pub(super) struct OpenRead {
    id: String,
    file: Arc<TokioMutex<File>>,
    size: u64,
    generation: u64,
    pending: HashMap<String, AbortHandle>,
}

impl Drop for OpenRead {
    fn drop(&mut self) {
        for task in self.pending.values() {
            task.abort();
        }
    }
}

pub(super) async fn open_regular(path: &std::path::Path) -> std::io::Result<(File, u64)> {
    if !tokio::fs::metadata(path).await?.is_file() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Expected a regular file",
        ));
    }
    let file = File::open(path).await?;
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Expected a regular file",
        ));
    }
    Ok((file, meta.len()))
}

impl FileTransferDispatcher {
    pub(super) async fn open_read(&self, conn: &str, req: DownloadRequest, cancelled: &AtomicBool) {
        let id = req.transfer_id;
        let generation = self
            .policy
            .capability(SecurityPermissionType::FileTransfer)
            .generation;
        // Authorize before touching the filesystem so unauthorized callers
        // cannot probe file existence, type, or size.
        if !self.permission_for(conn, false).await {
            self.fail_transfer(
                conn,
                &id,
                DeskErrorCode::PERMISSION_ERROR,
                "File transfer denied".into(),
            )
            .await;
            return;
        }
        if cancelled.load(Ordering::SeqCst)
            || !self.inner.lock().await.active_connections.contains(conn)
        {
            return;
        }
        if generation
            != self
                .policy
                .capability(SecurityPermissionType::FileTransfer)
                .generation
        {
            self.fail_transfer(
                conn,
                &id,
                DeskErrorCode::PERMISSION_ERROR,
                "File transfer policy changed".into(),
            )
            .await;
            return;
        }
        let path = PathBuf::from(req.file_path);
        let (file, size) = match open_regular(&path).await {
            Ok(file) => file,
            Err(e) => {
                let code = match e.kind() {
                    ErrorKind::NotFound | ErrorKind::InvalidInput => {
                        DeskErrorCode::FILE_PATH_NOT_FOUND
                    }
                    _ => DeskErrorCode::SYSTEM_ERROR,
                };
                self.fail_transfer(conn, &id, code, e.to_string()).await;
                return;
            }
        };
        let mut state = self.inner.lock().await;
        if cancelled.load(Ordering::SeqCst) || !state.active_connections.contains(conn) {
            return;
        }
        if generation
            != self
                .policy
                .capability(SecurityPermissionType::FileTransfer)
                .generation
        {
            drop(state);
            self.fail_transfer(
                conn,
                &id,
                DeskErrorCode::PERMISSION_ERROR,
                "File transfer policy changed".into(),
            )
            .await;
            return;
        }
        if state.previews.contains_key(conn) {
            drop(state);
            self.fail_transfer(
                conn,
                &id,
                DeskErrorCode::INVALID_STATE,
                "A file is already open".into(),
            )
            .await;
            return;
        }
        let key = TransferKey::new(conn, &id);
        state.activities.insert(key);
        state.previews.insert(
            conn.to_owned(),
            OpenRead {
                id: id.clone(),
                file: Arc::new(TokioMutex::new(file)),
                size,
                generation,
                pending: HashMap::new(),
            },
        );
        let _ = self
            .activity_sender
            .send(WorkerToService::FileTransferStarted(
                FileTransferStartedPayload {
                    connection_id: conn.to_owned(),
                    transfer_id: id.clone(),
                    direction: FileTransferDirection::Download,
                    file_name: sanitized_file_name(
                        &path.file_name().unwrap_or_default().to_string_lossy(),
                    ),
                    total_bytes: size,
                },
            ));
        drop(state);
        if self
            .emit_text(
                conn,
                FileTransferMessage::FileReadOpened(FileReadOpened {
                    transfer_id: id.clone(),
                    file_size: size,
                }),
            )
            .await
            .is_err()
        {
            self.close_read(conn, &id, FileTransferOutcome::Failed)
                .await;
        }
    }

    pub(super) async fn close_read(&self, conn: &str, id: &str, outcome: FileTransferOutcome) {
        let mut state = self.inner.lock().await;
        if state.previews.get(conn).is_some_and(|open| open.id == id) {
            state.previews.remove(conn);
            state.activities.remove(&TransferKey::new(conn, id));
            let _ = self
                .activity_sender
                .send(WorkerToService::FileTransferFinished(
                    FileTransferFinishedPayload {
                        connection_id: conn.to_owned(),
                        transfer_id: id.to_owned(),
                        outcome,
                    },
                ));
        }
    }

    pub(super) async fn abort_read(&self, conn: &str, id: &str, outcome: FileTransferOutcome) {
        let mut state = self.inner.lock().await;
        if let Some(open) = state.previews.get_mut(conn)
            && let Some(task) = open.pending.remove(id)
        {
            task.abort();
            return;
        }
        drop(state);
        self.close_read(conn, id, outcome).await;
    }

    /// Drop paused readers as well as requests that are actively reading.
    pub(crate) async fn refresh_preview_policy(&self) {
        let readers = {
            let state = self.inner.lock().await;
            let current = self
                .policy
                .capability(SecurityPermissionType::FileTransfer)
                .generation;
            state
                .previews
                .iter()
                .filter(|(_, open)| open.generation != current)
                .map(|(connection, open)| (connection.clone(), open.id.clone()))
                .collect::<Vec<_>>()
        };
        for (connection, id) in readers {
            self.close_read(&connection, &id, FileTransferOutcome::Cancelled)
                .await;
            self.fail_transfer(
                &connection,
                &id,
                DeskErrorCode::PERMISSION_ERROR,
                "File transfer policy changed".into(),
            )
            .await;
        }
    }

    pub(super) async fn read_range(&self, conn: &str, req: ReadFileRange) {
        if !self.permission_for(conn, false).await {
            self.close_read(conn, &req.read_id, FileTransferOutcome::Failed)
                .await;
            self.fail_transfer(
                conn,
                &req.transfer_id,
                DeskErrorCode::PERMISSION_ERROR,
                "File transfer denied".into(),
            )
            .await;
            return;
        }
        let mut state = self.inner.lock().await;
        let Some(open) = state
            .previews
            .get_mut(conn)
            .filter(|open| open.id == req.read_id)
        else {
            drop(state);
            self.fail_transfer(
                conn,
                &req.transfer_id,
                DeskErrorCode::INVALID_STATE,
                "File is closed".into(),
            )
            .await;
            return;
        };
        if open.generation
            != self
                .policy
                .capability(SecurityPermissionType::FileTransfer)
                .generation
            || req.transfer_id.len() != 36
            || req.transfer_id == req.read_id
            || req.length == 0
            || req.length > MAX_RANGE
            || req
                .offset
                .checked_add(req.length as u64)
                .is_none_or(|end| end > open.size)
            || open.pending.len() >= MAX_PENDING
            || open.pending.contains_key(&req.transfer_id)
        {
            drop(state);
            self.fail_transfer(
                conn,
                &req.transfer_id,
                DeskErrorCode::INVALID_STATE,
                "Invalid read range".into(),
            )
            .await;
            return;
        }
        let id = req.transfer_id.clone();
        let file = open.file.clone();
        let worker = self.clone();
        let conn = conn.to_owned();
        let task = tokio::spawn(async move {
            let mut buf = vec![0; req.length];
            let result = async {
                let mut file = file.lock().await;
                file.seek(SeekFrom::Start(req.offset)).await?;
                file.read_exact(&mut buf).await
            }
            .await;
            let failure = match result {
                Ok(_) => {
                    // The browser correlates the binary header to the range. The daemon
                    // reports transport failure against the owning open file.
                    let frame = build_binary_chunk(&req.transfer_id, 0, &buf);
                    worker
                        .emit_binary(&conn, &req.read_id, frame)
                        .await
                        .err()
                        .map(|error| error.to_string())
                }
                Err(error) => Some(error.to_string()),
            };
            let mut state = worker.inner.lock().await;
            let Some(open) = state
                .previews
                .get_mut(&conn)
                .filter(|open| open.id == req.read_id)
            else {
                return;
            };
            open.pending.remove(&req.transfer_id);
            drop(state);
            if let Some(error) = failure {
                worker
                    .close_read(&conn, &req.read_id, FileTransferOutcome::Failed)
                    .await;
                worker
                    .fail_transfer(&conn, &req.read_id, DeskErrorCode::SYSTEM_ERROR, error)
                    .await;
            }
        });
        open.pending.insert(id, task.abort_handle());
    }
}
