//! Chrome Native Messaging stdio shim bridging stdin/stdout <-> local IPC.
//! Zero log output is emitted to stdout so the 4-byte LE framing stays intact.

use super::ipc_transport::{self, MAX_IPC_FRAME_BYTES, read_frame, write_frame};
use base64::Engine as _;
use desk_agent_protocol::browser_control::BROWSER_CONTROL_SCHEMA_VERSION;
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;

pub const MAX_DIRECT_STDOUT_FRAME_BYTES: usize = 768 * 1024;
pub const CHUNK_RAW_UTF8_BYTES: usize = 512 * 1024;
const NATIVE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Debug, Serialize)]
struct OutboundChunk<'a> {
    schema_version: u16,
    #[serde(rename = "type")]
    message_type: &'static str,
    stream_id: &'a str,
    index: usize,
    total: usize,
    data_base64: String,
}

pub fn encode_outbound_frames(payload: &[u8], stream_id: &str) -> std::io::Result<Vec<Vec<u8>>> {
    if payload.is_empty() || payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "outbound frame size out of bounds",
        ));
    }
    if std::str::from_utf8(payload).is_err() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "outbound frame is not valid UTF-8",
        ));
    }
    if payload.len() <= MAX_DIRECT_STDOUT_FRAME_BYTES {
        return Ok(vec![payload.to_vec()]);
    }
    let chunks: Vec<&[u8]> = payload.chunks(CHUNK_RAW_UTF8_BYTES).collect();
    let total = chunks.len();
    let mut frames = Vec::with_capacity(total);
    for (index, slice) in chunks.into_iter().enumerate() {
        let envelope = OutboundChunk {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            message_type: "chunk",
            stream_id,
            index,
            total,
            data_base64: base64::engine::general_purpose::STANDARD.encode(slice),
        };
        let encoded = serde_json::to_vec(&envelope).map_err(std::io::Error::other)?;
        frames.push(encoded);
    }
    Ok(frames)
}

fn read_stdio_frame(reader: &mut impl std::io::Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut header = [0_u8; 4];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = usize::try_from(u32::from_le_bytes(header))
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid frame size"))?;
    if len == 0 || len > MAX_IPC_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "native messaging stdin frame out of bounds",
        ));
    }
    let mut payload = vec![0_u8; len];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

fn write_stdio_frame(writer: &mut impl std::io::Write, payload: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

pub fn run() -> i32 {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return 1;
    };
    runtime.block_on(run_async())
}

async fn run_async() -> i32 {
    let Ok(Ok(stream)) =
        tokio::time::timeout(NATIVE_CONNECT_TIMEOUT, ipc_transport::connect_default()).await
    else {
        return 1;
    };
    bridge_stream(stream).await
}

pub(crate) async fn bridge_stream(stream: ipc_transport::IpcStream) -> i32 {
    let (mut ipc_reader, mut ipc_writer) = tokio::io::split(stream);
    let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(16);
    let (stdout_tx, mut stdout_rx) = mpsc::channel::<Vec<u8>>(16);
    let (stdout_done_tx, stdout_done_rx) = tokio::sync::oneshot::channel::<bool>();

    // Use detached OS threads rather than `spawn_blocking` so a blocked stdin
    // or stdout read/write can never stall `tokio::runtime::Runtime::drop`.
    let _ = std::thread::Builder::new()
        .name("browser-bridge-stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut lock = stdin.lock();
            while let Ok(Some(frame)) = read_stdio_frame(&mut lock) {
                if stdin_tx.blocking_send(frame).is_err() {
                    break;
                }
            }
        });

    let _ = std::thread::Builder::new()
        .name("browser-bridge-stdout".into())
        .spawn(move || {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            let mut ok = true;
            while let Some(frame) = stdout_rx.blocking_recv() {
                if write_stdio_frame(&mut lock, &frame).is_err() {
                    ok = false;
                    break;
                }
            }
            let _ = stdout_done_tx.send(ok);
        });

    let write_ipc = async {
        while let Some(frame) = stdin_rx.recv().await {
            if write_frame(&mut ipc_writer, &frame).await.is_err() {
                return 1;
            }
        }
        0
    };

    let next_stream_id = AtomicU64::new(1);
    let read_ipc = async {
        loop {
            match read_frame(&mut ipc_reader).await {
                Ok(Some(payload)) => {
                    let id = format!("nh-{}", next_stream_id.fetch_add(1, Ordering::Relaxed));
                    let Ok(frames) = encode_outbound_frames(&payload, &id) else {
                        return 1;
                    };
                    for frame in frames {
                        if stdout_tx.send(frame).await.is_err() {
                            return 1;
                        }
                    }
                }
                Ok(None) => return 0,
                Err(_) => return 1,
            }
        }
    };

    let code = tokio::select! {
        c = write_ipc => c,
        c = read_ipc => c,
    };
    drop(stdout_tx);
    let _ = tokio::time::timeout(std::time::Duration::from_millis(200), stdout_done_rx).await;
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn small_outbound_payload_passes_through_without_chunking() {
        let payload = br#"{"schema_version":1,"type":"hello_ack"}"#;
        let frames = encode_outbound_frames(payload, "s-1").unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0], payload);
    }

    #[test]
    fn oversized_and_adversarially_escaped_payload_chunks_stay_below_1mib() {
        // Multi-byte UTF-8 + dense quotes/backslashes that previously inflated >2x when escaped.
        let mut text = String::new();
        while text.len() < 1_200_000 {
            text.push_str(r#"\"你好🚀"\"#);
        }
        let payload = serde_json::json!({
            "schema_version": 1,
            "type": "request",
            "request_id": "big-1",
            "action": { "text": text }
        });
        let raw = serde_json::to_vec(&payload).unwrap();
        assert!(raw.len() > MAX_DIRECT_STDOUT_FRAME_BYTES);

        let frames = encode_outbound_frames(&raw, "stream-42").unwrap();
        assert!(frames.len() >= 2);
        let mut reassembled = Vec::new();
        for (idx, frame) in frames.iter().enumerate() {
            assert!(
                frame.len() < 1024 * 1024,
                "chunk frame {} exceeded Chrome 1 MiB cap: {}",
                idx,
                frame.len()
            );
            let env: Value = serde_json::from_slice(frame).unwrap();
            assert_eq!(env["schema_version"], 1);
            assert_eq!(env["type"], "chunk");
            assert_eq!(env["stream_id"], "stream-42");
            assert_eq!(env["index"], idx);
            assert_eq!(env["total"], frames.len());
            let chunk_bytes = base64::engine::general_purpose::STANDARD
                .decode(env["data_base64"].as_str().unwrap())
                .unwrap();
            reassembled.extend_from_slice(&chunk_bytes);
        }
        assert_eq!(reassembled, raw);
    }

    #[test]
    fn stdio_frame_round_trip() {
        let mut buf = Vec::new();
        write_stdio_frame(&mut buf, br#"{"ok":true}"#).unwrap();
        let mut cursor = std::io::Cursor::new(buf);
        assert_eq!(
            read_stdio_frame(&mut cursor).unwrap().unwrap(),
            br#"{"ok":true}"#
        );
        assert!(read_stdio_frame(&mut cursor).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn bridge_stream_and_runtime_drop_promptly_on_ipc_eof() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let start = std::time::Instant::now();
        let code = rt.block_on(async {
            let (client, server) = tokio::net::UnixStream::pair().unwrap();
            drop(server);
            bridge_stream(client).await
        });
        assert_eq!(code, 0);
        drop(rt);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "runtime drop must not stall on detached stdio threads"
        );
    }
}
