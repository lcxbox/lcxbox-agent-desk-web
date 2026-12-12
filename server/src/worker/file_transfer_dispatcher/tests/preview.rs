use super::*;
use serde_json::{Value, json};
use std::io::{Seek, Write};

const OPEN: &str = "00000000-0000-4000-8000-000000000001";
const RANGE: &str = "00000000-0000-4000-8000-000000000002";

async fn command(d: &FileTransferDispatcher, connection: &str, msg: Value) {
    d.handle_command(FileTransferPayload {
        connection_id: connection.into(),
        data: serde_json::to_vec(&msg).unwrap(),
        is_text: true,
        transfer_id: None,
    })
    .await;
}

async fn open(
    d: &FileTransferDispatcher,
    rx: &mut Box<dyn EventReceiver<FileTransferPayload>>,
    path: &std::path::Path,
) -> FileTransferMessage {
    command(
        d,
        "owner",
        json!({"type":"open_file_read","transfer_id":OPEN,"file_path":path}),
    )
    .await;
    loop {
        let message = expect_message(rx).await;
        if !matches!(message, FileTransferMessage::FileReadStateChanged(_)) {
            return message;
        }
    }
}

async fn read(d: &FileTransferDispatcher, connection: &str, offset: u64, length: usize) {
    command(d, connection, json!({"type":"read_file_range","read_id":OPEN,"transfer_id":RANGE,"offset":offset,"length":length})).await;
}

#[tokio::test]
async fn reads_exact_sparse_tail_and_retires_only_the_file_channel() {
    let (d, mut rx) = dispatcher();
    d.start_connection(&start_payload("owner")).await;
    d.start_connection(&start_payload("other")).await;
    let mut sample = tempfile::NamedTempFile::new().unwrap();
    let offset = (1u64 << 32) + 23;
    sample.seek(std::io::SeekFrom::Start(offset)).unwrap();
    sample.write_all(b"tail").unwrap();
    assert!(
        matches!(open(&d, &mut rx, sample.path()).await, FileTransferMessage::FileReadOpened(f) if f.file_size == offset + 4)
    );

    read(&d, "other", offset, 4).await;
    expect_only_transfer_error(&mut rx, RANGE, DeskErrorCode::INVALID_STATE).await;
    read(&d, "owner", offset, 5).await;
    expect_only_transfer_error(&mut rx, RANGE, DeskErrorCode::INVALID_STATE).await;
    read(&d, "owner", offset, 4).await;
    let frame = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!frame.is_text);
    assert_eq!(frame.transfer_id.as_deref(), Some(OPEN));
    let (id, index, bytes) = parse_binary_chunk(&frame.data).unwrap();
    assert_eq!(id, RANGE);
    assert_eq!(index, 0);
    assert_eq!(bytes, b"tail");
    command(&d, "owner", json!({"type":"close_file_transfers"})).await;
    read(&d, "owner", 0, 1).await;
    expect_only_transfer_error(&mut rx, RANGE, DeskErrorCode::INVALID_STATE).await;
    assert!(d.inner.lock().await.active_connections.contains("owner"));
    assert!(d.inner.lock().await.activities.is_empty());
}

#[tokio::test]
async fn premature_eof_releases_reader_and_reports_its_id() {
    let (d, mut rx) = dispatcher();
    d.start_connection(&start_payload("owner")).await;
    let sample = tempfile::NamedTempFile::new().unwrap();
    sample.as_file().set_len(512).unwrap();
    assert!(matches!(
        open(&d, &mut rx, sample.path()).await,
        FileTransferMessage::FileReadOpened(_)
    ));
    sample.as_file().set_len(1).unwrap();
    read(&d, "owner", 0, 4).await;
    expect_only_transfer_error(&mut rx, OPEN, DeskErrorCode::SYSTEM_ERROR).await;
    assert!(d.inner.lock().await.activities.is_empty());
    read(&d, "owner", 0, 1).await;
    expect_only_transfer_error(&mut rx, RANGE, DeskErrorCode::INVALID_STATE).await;
}

#[tokio::test]
async fn denied_preview_reports_permission_without_opening_a_file() {
    let (d, mut rx) = dispatcher_with_setting(Some(false));
    d.start_connection(&start_payload("owner")).await;
    assert!(
        matches!(open(&d, &mut rx, std::path::Path::new("missing")).await,
        FileTransferMessage::TransferError(e) if e.transfer_id == OPEN && e.error_code == DeskErrorCode::PERMISSION_ERROR)
    );
    assert!(d.inner.lock().await.previews.is_empty());
}

#[tokio::test]
async fn revoking_transfer_permission_retires_a_paused_reader() {
    let (mut d, mirror) = dispatcher_with_mirror(Some(true));
    let (tx, mut rx) = inprocess::make_event_inprocess_with_cap::<FileTransferPayload>(16);
    d.file_sender = tx;
    d.start_connection(&start_payload("owner")).await;
    let sample = tempfile::NamedTempFile::new().unwrap();
    assert!(matches!(
        open(&d, &mut rx, sample.path()).await,
        FileTransferMessage::FileReadOpened(_)
    ));
    let mut published = mirror.snapshot();
    published.set_capability(SecurityPermissionType::FileTransfer, Some(false));
    mirror.apply(published);
    d.refresh_preview_policy().await;
    expect_only_transfer_error(&mut rx, OPEN, DeskErrorCode::PERMISSION_ERROR).await;
    let state = d.inner.lock().await;
    assert!(state.activities.is_empty());
    assert!(state.previews.is_empty());
}

#[tokio::test]
async fn closing_a_reader_aborts_blocked_sends_without_blocking_the_file_lane() {
    let (d, mut rx) = dispatcher_with_file_cap(Some(true), 1);
    d.start_connection(&start_payload("owner")).await;
    let sample = tempfile::NamedTempFile::new().unwrap();
    sample.as_file().set_len(10).unwrap();
    assert!(matches!(
        open(&d, &mut rx, sample.path()).await,
        FileTransferMessage::FileReadOpened(_)
    ));
    // Fill the one-slot output queue before issuing reads.
    d.emit_binary("owner", "other", vec![42]).await.unwrap();
    for index in 0..8 {
        let tid = format!("10000000-0000-4000-8000-{index:012}");
        command(&d, "owner", json!({"type":"read_file_range","read_id":OPEN,"transfer_id":tid,"offset":index,"length":1})).await;
    }
    command(&d, "owner", json!({"type":"close_file_transfers"})).await;
    assert!(d.inner.lock().await.previews.is_empty());
    assert_eq!(rx.recv().await.unwrap().data, vec![42]);
    assert_no_message(&mut rx).await;
}

#[tokio::test]
async fn a_daemon_send_failure_finishes_the_open_file_as_failed() {
    let (mut d, mut rx) = dispatcher();
    let (events, mut activity) = mpsc::unbounded_channel();
    d.activity_sender = events;
    d.start_connection(&start_payload("owner")).await;
    let sample = tempfile::NamedTempFile::new().unwrap();
    assert!(matches!(
        open(&d, &mut rx, sample.path()).await,
        FileTransferMessage::FileReadOpened(_)
    ));
    assert!(matches!(
        activity.recv().await,
        Some(WorkerToService::FileTransferStarted(_))
    ));
    d.handle_send_failed(FileTransferSendFailedPayload {
        connection_id: "owner".into(),
        transfer_id: Some(OPEN.into()),
        chunk_index: Some(0),
        kind: FileTransferSendErrorKind::TransportClosed,
        error: "channel closed".into(),
    })
    .await;
    expect_only_transfer_error(&mut rx, OPEN, DeskErrorCode::SYSTEM_ERROR).await;
    assert!(
        matches!(activity.try_recv(), Ok(WorkerToService::FileTransferFinished(f)) if f.transfer_id == OPEN && f.outcome == FileTransferOutcome::Failed)
    );
    assert!(activity.try_recv().is_err());
}

#[tokio::test]
async fn missing_or_non_regular_preview_reports_file_path_not_found() {
    let (d, mut rx) = dispatcher();
    d.start_connection(&start_payload("owner")).await;
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent.mp4");
    assert!(matches!(
        open(&d, &mut rx, &missing).await,
        FileTransferMessage::TransferError(e)
            if e.transfer_id == OPEN && e.error_code == DeskErrorCode::FILE_PATH_NOT_FOUND
    ));
    assert!(matches!(
        open(&d, &mut rx, dir.path()).await,
        FileTransferMessage::TransferError(e)
            if e.transfer_id == OPEN && e.error_code == DeskErrorCode::FILE_PATH_NOT_FOUND
    ));
}
