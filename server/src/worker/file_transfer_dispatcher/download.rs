use super::*;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncSeekExt};

const MAX_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) struct PreviewDownload {
    pub(super) limit: u64,
    pub(super) generation: u64,
}

// Fill the advertised chunk even on short reads. Check EOF after the
// announced size so a growing file never gets a completion for its prefix.
async fn preview_chunk(
    file: &mut (impl AsyncRead + Unpin),
    buf: &mut [u8],
    remaining: u64,
) -> std::io::Result<usize> {
    if remaining == 0 {
        if file.read(&mut buf[..1]).await? != 0 {
            return Err(std::io::Error::other("File grew during preview"));
        }
        return Ok(0);
    }
    let n = remaining.min(buf.len() as u64) as usize;
    file.read_exact(&mut buf[..n]).await
}

/// What one download announces to the browser and streams against, settled
/// before the first chunk goes out.
pub(super) struct DownloadPlan {
    pub(super) file_name: String,
    pub(super) file_size: u64,
    pub(super) chunk_size: usize,
    pub(super) total_chunks: u64,
    pub(super) preview: Option<PreviewDownload>,
}

impl FileTransferDispatcher {
    pub(super) async fn start_download(
        &self,
        connection_id: String,
        req: DownloadRequest,
        cancellation: Option<Arc<AtomicBool>>,
    ) {
        let dispatcher = self.clone();

        let transfer_id = req.transfer_id.clone();
        let key = TransferKey::new(&connection_id, &transfer_id);
        // Registered before this handler returns, not inside the task
        // below. A `TransferCancel` can be the very next frame on this
        // lane, and it is only recorded for a download that is
        // registered — so registering later would let a cancel that
        // arrives while the task is still opening the file be dropped,
        // and the whole file would go out to a peer that asked for it to
        // stop. The task releases this on its way out, whichever way it
        // leaves, so nothing accumulates.
        let mut inner = self.inner.lock().await;
        if cancellation
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
            || !inner.active_connections.contains(&connection_id)
        {
            return;
        }
        inner.pending_requests.remove(&key);
        let task_key = key.clone();
        let task = tokio::spawn(async move {
            let outcome = dispatcher.serve_download(connection_id.clone(), req).await;
            {
                let mut inner = dispatcher.inner.lock().await;
                inner.live_downloads.remove(&key);
                inner.cancelled_transfers.remove(&key);
            }
            if let Err(e) = outcome {
                error!("[FileTransferDispatcher] download error: {e}");
                dispatcher
                    .finish_activity(&connection_id, &transfer_id, FileTransferOutcome::Failed)
                    .await;
            }
        });
        inner.live_downloads.insert(task_key, task.abort_handle());
    }

    pub(super) async fn serve_download(
        &self,
        connection_id: String,
        req: DownloadRequest,
    ) -> std::io::Result<()> {
        let path = PathBuf::from(&req.file_path);
        let preview = req.preview_limit.map(|limit| PreviewDownload {
            limit: limit.min(MAX_PREVIEW_BYTES),
            generation: self
                .policy
                .capability(SecurityPermissionType::FileTransfer)
                .generation,
        });
        if preview.is_some() && !self.permission_for(&connection_id, false).await {
            self.fail_transfer(
                &connection_id,
                &req.transfer_id,
                DeskErrorCode::PERMISSION_ERROR,
                "File transfer denied".into(),
            )
            .await;
            return Ok(());
        }
        let (mut file, file_size) = match preview::open_regular(&path).await {
            Ok(opened) => opened,
            Err(error) => {
                let code = match error.kind() {
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput => {
                        DeskErrorCode::FILE_PATH_NOT_FOUND
                    }
                    _ => DeskErrorCode::SYSTEM_ERROR,
                };
                self.fail_transfer(
                    &connection_id,
                    &req.transfer_id,
                    code,
                    format!("Could not open {}: {error}", req.file_path),
                )
                .await;
                return Ok(());
            }
        };
        let file_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let chunk_size = FILE_TRANSFER_CHUNK_SIZE_TX;
        let total_chunks = file_size.div_ceil(chunk_size as u64);
        if !self
            .start_activity(
                &connection_id,
                &req.transfer_id,
                FileTransferDirection::Download,
                &file_name,
                file_size,
            )
            .await
        {
            self.emit_text(
                &connection_id,
                FileTransferMessage::TransferError(TransferError {
                    transfer_id: req.transfer_id.clone(),
                    error_code: DeskErrorCode::INVALID_STATE,
                    message: "Transfer id is already active on this connection".to_string(),
                }),
            )
            .await
            .ok();
            return Ok(());
        }

        if let (Some(settings), Some(expected)) = (preview, req.if_preview_sha256)
            && file_size <= settings.limit
        {
            let key = TransferKey::new(&connection_id, &req.transfer_id);
            match self
                .validate_preview(&key, &mut file, file_size, settings, &expected)
                .await
            {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) => {
                    self.fail_download(
                        &connection_id,
                        &req.transfer_id,
                        DeskErrorCode::SYSTEM_ERROR,
                        error.to_string(),
                    )
                    .await;
                    return Err(error);
                }
            }
        }
        let plan = DownloadPlan {
            file_name,
            file_size,
            chunk_size,
            total_chunks,
            preview,
        };
        self.stream_download(&connection_id, &req.transfer_id, file, plan)
            .await
    }

    /// Return true if validation ended this transfer. A mismatch rewinds the
    /// same handle so a path replacement cannot redirect the pending download.
    async fn validate_preview(
        &self,
        key: &TransferKey,
        file: &mut tokio::fs::File,
        size: u64,
        settings: PreviewDownload,
        expected: &str,
    ) -> std::io::Result<bool> {
        let mut digest = Sha256::new();
        let mut buf = vec![0; FILE_TRANSFER_CHUNK_SIZE_TX];
        let mut remaining = size;
        if self.download_stopped(key, Some(settings)).await {
            return Ok(true);
        }
        loop {
            let n = preview_chunk(file, &mut buf, remaining).await?;
            if self.download_stopped(key, Some(settings)).await {
                return Ok(true);
            }
            if n == 0 {
                break;
            }
            remaining -= n as u64;
            digest.update(&buf[..n]);
        }
        let actual = format!("{:x}", digest.finalize());
        if expected != actual {
            file.rewind().await?;
            return Ok(false);
        }
        self.complete_download(
            &key.connection_id,
            &key.transfer_id,
            Some(actual),
            Some(true),
        )
        .await;
        Ok(true)
    }

    async fn fail_download(
        &self,
        connection_id: &str,
        transfer_id: &str,
        code: DeskErrorCode,
        message: String,
    ) {
        self.fail_transfer(connection_id, transfer_id, code, message)
            .await;
        self.finish_activity(connection_id, transfer_id, FileTransferOutcome::Failed)
            .await;
    }

    async fn download_stopped(&self, key: &TransferKey, preview: Option<PreviewDownload>) -> bool {
        if self.inner.lock().await.cancelled_transfers.remove(key) {
            self.finish_activity(
                &key.connection_id,
                &key.transfer_id,
                FileTransferOutcome::Cancelled,
            )
            .await;
            return true;
        }
        if let Some(settings) = preview
            && settings.generation
                != self
                    .policy
                    .capability(SecurityPermissionType::FileTransfer)
                    .generation
        {
            self.fail_download(
                &key.connection_id,
                &key.transfer_id,
                DeskErrorCode::PERMISSION_ERROR,
                "File transfer permission changed".into(),
            )
            .await;
            return true;
        }
        false
    }

    /// Stream one download's chunks over the file lane.
    ///
    /// Split from [`Self::serve_download`] so the announcement and the chunk loop
    /// read as one piece; the registration that bounds `cancelled_transfers` is
    /// taken and released by the caller that spawned this.
    ///
    /// Generic over the source so a test can hand it a reader that fails partway.
    /// A read that fails mid-stream leaves the browser with half a file and no
    /// reason to stop waiting for the rest, so it is a path worth pinning, and a
    /// real file cannot be made to do it on demand.
    pub(super) async fn stream_download<R: tokio::io::AsyncRead + Unpin>(
        &self,
        connection_id: &str,
        transfer_id: &str,
        mut file: R,
        plan: DownloadPlan,
    ) -> std::io::Result<()> {
        let DownloadPlan {
            file_name,
            file_size,
            chunk_size,
            total_chunks,
            preview,
        } = plan;
        let key = TransferKey::new(connection_id, transfer_id);
        if preview.is_some() && self.download_stopped(&key, preview).await {
            return Ok(());
        }
        if let Err(e) = self
            .emit_text(
                connection_id,
                FileTransferMessage::DownloadResponse(DownloadResponse {
                    transfer_id: transfer_id.to_string(),
                    file_name,
                    file_size,
                    chunk_size,
                    total_chunks,
                }),
            )
            .await
        {
            warn!(
                "[FileTransferDispatcher] {}: download {} aborted before open: {e}",
                connection_id, transfer_id
            );
            self.finish_activity(connection_id, transfer_id, FileTransferOutcome::Failed)
                .await;
            return Ok(());
        }
        // The metadata frame lets a controller with no directory entry show
        // the size error before any bytes have been sent.
        if preview.is_some_and(|p| file_size > p.limit) {
            self.fail_download(
                connection_id,
                transfer_id,
                DeskErrorCode::INVALID_PARAMS,
                "Preview size limit exceeded".into(),
            )
            .await;
            return Ok(());
        }
        let mut digest = preview.map(|_| Sha256::new());
        let mut remaining = file_size;
        let mut buf = vec![0u8; chunk_size];
        let mut chunk_index: u32 = 0;
        let mut window = DownloadWindow::default();
        info!(
            "[FileTransferDispatcher] download {} starting: {} chunks",
            transfer_id, total_chunks
        );
        loop {
            if self.download_stopped(&key, preview).await {
                return Ok(());
            }
            let iter_start = Instant::now();
            let read_start = Instant::now();
            let read = if preview.is_some() {
                preview_chunk(&mut file, &mut buf, remaining).await
            } else {
                file.read(&mut buf).await
            };
            let n = match read {
                Ok(value) => value,
                Err(error) => {
                    // The browser has a half-written file and no reason yet to
                    // stop waiting for the rest of it; say what went wrong
                    // before the activity ends.
                    self.fail_download(
                        connection_id,
                        transfer_id,
                        DeskErrorCode::SYSTEM_ERROR,
                        format!("Read failed at chunk {chunk_index}: {error}"),
                    )
                    .await;
                    return Err(error);
                }
            };
            let read_elapsed = read_start.elapsed();
            if let Some(hash) = &mut digest {
                if self.download_stopped(&key, preview).await {
                    return Ok(());
                }
                hash.update(&buf[..n]);
                remaining -= n as u64;
            }
            if n == 0 {
                break;
            }
            let build_start = Instant::now();
            let chunk_bytes = build_binary_chunk(transfer_id, chunk_index, &buf[..n]);
            let build_elapsed = build_start.elapsed();
            // Fail-fast on file-lane closure: dropping `file` here
            // releases the OS handle promptly. Continuing to read
            // would just fill memory while no one drains.
            let emit_start = Instant::now();
            if let Err(e) = self
                .emit_binary(connection_id, transfer_id, chunk_bytes)
                .await
            {
                warn!(
                    "[FileTransferDispatcher] {}: download {} aborted at chunk {}: {e}",
                    connection_id, transfer_id, chunk_index
                );
                self.finish_activity(connection_id, transfer_id, FileTransferOutcome::Failed)
                    .await;
                return Ok(());
            }
            let emit_elapsed = emit_start.elapsed();
            window.record(
                n as u64,
                read_elapsed,
                build_elapsed,
                emit_elapsed,
                iter_start.elapsed(),
            );
            if window.is_full() {
                if let Some(line) = window.flush_line(transfer_id, "ft-metrics") {
                    info!("{line}");
                }
                window.reset();
            }
            chunk_index += 1;
            if chunk_index.is_multiple_of(YIELD_EVERY_N_CHUNKS) {
                tokio::task::yield_now().await;
            }
        }
        // Flush any trailing partial window so a small file or the
        // last few chunks of a large file still surface in the log.
        if let Some(line) = window.flush_line(transfer_id, "ft-metrics") {
            info!("{line}");
        }
        let checksum = digest.map(|hash| format!("{:x}", hash.finalize()));
        self.complete_download(connection_id, transfer_id, checksum, None)
            .await;
        Ok(())
    }

    async fn complete_download(
        &self,
        connection_id: &str,
        transfer_id: &str,
        preview_sha256: Option<String>,
        preview_unchanged: Option<bool>,
    ) {
        let message = FileTransferMessage::TransferComplete(TransferComplete {
            transfer_id: transfer_id.to_string(),
            resolved_file_name: None,
            resolved_target_dir: None,
            preview_sha256,
            preview_unchanged,
        });
        let outcome = match self.emit_text(connection_id, message).await {
            Ok(()) => {
                info!("[FileTransferDispatcher] download {transfer_id} completed");
                FileTransferOutcome::Completed
            }
            Err(e) => {
                warn!(
                    "[FileTransferDispatcher] {connection_id}: TransferComplete emit failed for {transfer_id}: {e}"
                );
                FileTransferOutcome::Failed
            }
        };
        self.finish_activity(connection_id, transfer_id, outcome)
            .await;
    }

    /// Emit a JSON-encoded control message over the file lane. Returns
    /// [`TransportError::Closed`] if the lane has gone away; serialization
    /// failures are programmer bugs (`FileTransferMessage` is plain
    /// serde) and are logged + dropped without surfacing as a transport
    /// error.
    pub(super) async fn emit_text(
        &self,
        connection_id: &str,
        msg: FileTransferMessage,
    ) -> Result<(), TransportError> {
        let transfer_id = transfer_id_of(&msg).map(str::to_string);
        let json = match serde_json::to_vec(&msg) {
            Ok(b) => b,
            Err(e) => {
                error!("[FileTransferDispatcher] serialize control message failed: {e}");
                return Ok(());
            }
        };
        self.emit_payload(connection_id, json, true, transfer_id)
            .await
    }

    pub(super) async fn emit_binary(
        &self,
        connection_id: &str,
        transfer_id: &str,
        data: Vec<u8>,
    ) -> Result<(), TransportError> {
        self.emit_payload(connection_id, data, false, Some(transfer_id.to_string()))
            .await
    }

    async fn emit_payload(
        &self,
        connection_id: &str,
        data: Vec<u8>,
        is_text: bool,
        transfer_id: Option<String>,
    ) -> Result<(), TransportError> {
        let payload = FileTransferPayload {
            connection_id: connection_id.to_string(),
            data,
            is_text,
            transfer_id,
        };
        // `send().await` parks on a full file lane (FILE_QUEUE_CAP = 32),
        // which is exactly the backpressure we want — see module docs.
        // It only returns `Err(Closed)` when the daemon-side receiver
        // has dropped (peer crash / shutdown), in which case callers
        // should fail-fast and release any open file handle.
        self.file_sender.send(payload).await
    }
}
