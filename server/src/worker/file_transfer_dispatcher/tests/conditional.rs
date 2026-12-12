use super::*;
use crate::worker::file_transfer_dispatcher::download::PreviewDownload;
use sha2::{Digest, Sha256};

const ID: &str = "00000000-0000-4000-8000-000000000901";

fn version(body: &[u8]) -> String {
    format!("{:x}", Sha256::digest(body))
}

fn request(path: &std::path::Path, candidate: Option<String>) -> DownloadRequest {
    DownloadRequest {
        transfer_id: ID.into(),
        file_path: path.to_string_lossy().into_owned(),
        preview_limit: Some(1024 * 1024),
        if_preview_sha256: candidate,
    }
}

async fn check_body(rx: &mut Box<dyn EventReceiver<FileTransferPayload>>, expected: &[u8]) {
    let FileTransferMessage::DownloadResponse(meta) = expect_message(rx).await else {
        panic!("missing preview header");
    };
    assert_eq!(meta.file_size, expected.len() as u64);
    assert_eq!(meta.transfer_id, ID);
    let mut bytes = Vec::new();
    for i in 0..meta.total_chunks {
        let frame = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!frame.is_text);
        let (id, index, chunk) = parse_binary_chunk(&frame.data).unwrap();
        assert_eq!(id, ID);
        assert_eq!(index as u64, i);
        bytes.extend_from_slice(chunk);
    }
    assert_eq!(bytes, expected);
    let FileTransferMessage::TransferComplete(done) = expect_message(rx).await else {
        panic!("missing preview completion");
    };
    assert_eq!(done.transfer_id, ID);
    assert_eq!(done.preview_sha256, Some(version(expected)));
    assert!(done.preview_unchanged.is_none());
}

#[tokio::test]
async fn only_an_exact_match_skips_metadata_and_binary_data() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("data.txt");
    let (d, mut rx) = dispatcher();
    d.start_connection(&start_payload("peer")).await;
    for mut body in [vec![b'a'; FILE_TRANSFER_CHUNK_SIZE_TX + 1], vec![]] {
        tokio::fs::write(&path, &body).await.unwrap();
        d.serve_download("peer".into(), request(&path, None))
            .await
            .unwrap();
        check_body(&mut rx, &body).await;
        let hash = version(&body);
        d.serve_download("peer".into(), request(&path, Some(hash.clone())))
            .await
            .unwrap();
        let FileTransferMessage::TransferComplete(done) = expect_message(&mut rx).await else {
            panic!("a hit must send only the completion");
        };
        assert_eq!(done.transfer_id, ID);
        assert_eq!(done.preview_unchanged, Some(true));
        assert_eq!(done.preview_sha256.as_ref(), Some(&hash));
        assert!(d.inner.lock().await.activities.is_empty());
        assert_no_message(&mut rx).await;
        if let Some(last) = body.last_mut() {
            *last = b'b';
            tokio::fs::write(&path, &body).await.unwrap();
            d.serve_download("peer".into(), request(&path, Some(hash)))
                .await
                .unwrap();
            check_body(&mut rx, &body).await;
        }
    }
}

#[tokio::test]
async fn size_limits_apply_even_to_a_matching_candidate() {
    let sample = tempfile::NamedTempFile::new().unwrap();
    let (d, mut rx) = dispatcher();
    d.start_connection(&start_payload("peer")).await;
    for (size, limit) in [(8, 7), (16 * 1024 * 1024 + 1, u64::MAX)] {
        sample.as_file().set_len(size).unwrap();
        let req = DownloadRequest {
            preview_limit: Some(limit),
            ..request(sample.path(), Some(version(&vec![0; size as usize])))
        };
        d.serve_download("peer".into(), req).await.unwrap();
        assert!(
            matches!(expect_message(&mut rx).await, FileTransferMessage::DownloadResponse(meta) if meta.file_size == size)
        );
        expect_only_transfer_error(&mut rx, ID, DeskErrorCode::INVALID_PARAMS).await;
        assert!(d.inner.lock().await.activities.is_empty());
    }
}

#[tokio::test]
async fn conditional_read_requires_permission_and_an_existing_file() {
    let dir = TempDir::new().unwrap();
    let req = request(&dir.path().join("deleted"), Some(version(b"before")));
    for (allowed, expected) in [
        (false, DeskErrorCode::PERMISSION_ERROR),
        (true, DeskErrorCode::FILE_PATH_NOT_FOUND),
    ] {
        let (d, mut rx) = dispatcher_with_setting(Some(allowed));
        d.start_connection(&start_payload("peer")).await;
        d.handle_command(FileTransferPayload {
            connection_id: "peer".into(),
            is_text: true,
            data: serde_json::to_vec(&FileTransferMessage::DownloadRequest(req.clone())).unwrap(),
            transfer_id: None,
        })
        .await;
        expect_only_transfer_error(&mut rx, ID, expected).await;
        assert!(d.inner.lock().await.activities.is_empty());
    }
}

fn plan(d: &FileTransferDispatcher) -> DownloadPlan {
    DownloadPlan {
        file_name: "small.txt".into(),
        file_size: 3,
        chunk_size: 3,
        total_chunks: 1,
        preview: Some(PreviewDownload {
            limit: 3,
            generation: d
                .policy
                .capability(SecurityPermissionType::FileTransfer)
                .generation,
        }),
    }
}

#[tokio::test]
async fn a_size_change_during_preview_never_completes_or_exceeds_the_budget() {
    let (d, mut rx) = dispatcher();
    d.start_connection(&start_payload("peer")).await;
    for body in [b"ab".as_slice(), b"abcd".as_slice()] {
        d.start_activity("peer", ID, FileTransferDirection::Download, "small.txt", 3)
            .await;
        assert!(d.stream_download("peer", ID, body, plan(&d)).await.is_err());
        assert!(matches!(
            expect_message(&mut rx).await,
            FileTransferMessage::DownloadResponse(_)
        ));
        if body.len() > 3 {
            let data = rx.recv().await.unwrap().data;
            assert_eq!(parse_binary_chunk(&data).unwrap().2, b"abc");
        }
        expect_only_transfer_error(&mut rx, ID, DeskErrorCode::SYSTEM_ERROR).await;
        assert!(d.inner.lock().await.activities.is_empty());
    }
}

#[tokio::test]
async fn revocation_or_cancellation_during_a_read_stops_the_preview() {
    for revoke in [true, false] {
        let (mut d, mirror) = dispatcher_with_mirror(Some(true));
        let (tx, mut rx) = inprocess::make_event_inprocess_with_cap::<FileTransferPayload>(8);
        d.file_sender = tx;
        d.start_connection(&start_payload("peer")).await;
        d.start_activity("peer", ID, FileTransferDirection::Download, "small.txt", 3)
            .await;
        let (mut write, read) = tokio::io::duplex(3);
        let stream = d.stream_download("peer", ID, read, plan(&d));
        let interrupt = async {
            assert!(matches!(
                expect_message(&mut rx).await,
                FileTransferMessage::DownloadResponse(_)
            ));
            if revoke {
                let mut change = mirror.snapshot();
                change.set_capability(SecurityPermissionType::FileTransfer, Some(false));
                mirror.apply(change);
            } else {
                d.inner
                    .lock()
                    .await
                    .cancelled_transfers
                    .insert(TransferKey::new("peer", ID));
            }
            write.write_all(b"abc").await.unwrap();
            write.shutdown().await.unwrap();
        };
        let (result, ()) = tokio::join!(stream, interrupt);
        result.unwrap();
        if revoke {
            expect_only_transfer_error(&mut rx, ID, DeskErrorCode::PERMISSION_ERROR).await;
        } else {
            assert_no_message(&mut rx).await;
        }
        assert!(d.inner.lock().await.activities.is_empty());
    }
}

#[tokio::test]
async fn short_reads_form_one_complete_preview_chunk() {
    let (d, mut rx) = dispatcher();
    d.start_connection(&start_payload("peer")).await;
    let (mut write, read) = tokio::io::duplex(1);
    let (stream, ()) = tokio::join!(d.stream_download("peer", ID, read, plan(&d)), async {
        write.write_all(b"abc").await.unwrap();
        write.shutdown().await.unwrap();
    });
    stream.unwrap();
    check_body(&mut rx, b"abc").await;
}

#[tokio::test]
async fn cancelled_conditional_requests_cannot_confirm_cache_hits() {
    let sample = tempfile::NamedTempFile::new().unwrap();
    let (d, mut rx) = dispatcher();
    d.start_connection(&start_payload("peer")).await;
    d.inner
        .lock()
        .await
        .cancelled_transfers
        .insert(TransferKey::new("peer", ID));
    d.serve_download("peer".into(), request(sample.path(), Some(version(b""))))
        .await
        .unwrap();
    assert_no_message(&mut rx).await;
    assert!(d.inner.lock().await.activities.is_empty());
}
