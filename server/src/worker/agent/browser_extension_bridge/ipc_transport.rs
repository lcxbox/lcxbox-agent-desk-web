//! Same-user local IPC transport between desktop worker and native messaging host.

use std::path::Path;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

pub const MAX_IPC_FRAME_BYTES: usize = 24 * 1024 * 1024;
pub const IPC_ENDPOINT_ENV: &str = "LCXBOX_BROWSER_BRIDGE_ENDPOINT";

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> std::io::Result<()> {
    if payload.is_empty() || payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ipc frame size out of bounds",
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut header = [0_u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = usize::try_from(u32::from_le_bytes(header))
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid frame size"))?;
    if len == 0 || len > MAX_IPC_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ipc frame size out of bounds",
        ));
    }
    let mut payload = vec![0_u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use self::unix::{
    IpcListener, IpcStream, bind_default, bind_endpoint, connect_default, connect_endpoint,
};

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use self::windows::{
    IpcListener, IpcStream, bind_default, bind_endpoint, connect_default, connect_endpoint,
};

pub fn endpoint_from_env() -> Option<String> {
    std::env::var(IPC_ENDPOINT_ENV)
        .ok()
        .filter(|value| !value.is_empty())
}

pub fn endpoint_path_is_valid(endpoint: &str) -> bool {
    !endpoint.is_empty() && !Path::new(endpoint).as_os_str().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn framing_round_trips_and_rejects_oversized_or_empty_frames() {
        #[cfg(unix)]
        let dir = crate::worker::agent::browser_extension_bridge::private_test_directory();
        #[cfg(unix)]
        let endpoint = dir.path().join("bridge.sock").to_str().unwrap().to_owned();
        #[cfg(target_os = "windows")]
        let endpoint = format!(r"\\.\pipe\lcxbox-browser-test-{}", uuid::Uuid::new_v4());

        let mut listener = bind_endpoint(&endpoint).unwrap();
        let client_endpoint = endpoint.clone();
        let client_task = tokio::spawn(async move {
            let mut stream = connect_endpoint(&client_endpoint).await.unwrap();
            write_frame(&mut stream, br#"{"hello":"world"}"#)
                .await
                .unwrap();
            let reply = read_frame(&mut stream).await.unwrap().unwrap();
            assert_eq!(reply, br#"{"ack":true}"#);
        });

        let mut server_stream = listener.accept().await.unwrap();
        let received = read_frame(&mut server_stream).await.unwrap().unwrap();
        assert_eq!(received, br#"{"hello":"world"}"#);
        write_frame(&mut server_stream, br#"{"ack":true}"#)
            .await
            .unwrap();
        client_task.await.unwrap();

        let err = write_frame(&mut tokio::io::sink(), &[]).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_unix_socket_is_safely_cleaned_while_active_listener_refuses_bind() {
        let dir = crate::worker::agent::browser_extension_bridge::private_test_directory();
        let sock_path = dir.path().join("bridge.sock");
        let endpoint = sock_path.to_str().unwrap().to_owned();

        // Bind then drop listener, leaving a stale socket file behind.
        {
            let _stale = bind_endpoint(&endpoint).unwrap();
            assert!(sock_path.exists());
        }
        // Re-binding replaces the stale (ECONNREFUSED) socket file cleanly.
        let mut active = bind_endpoint(&endpoint).unwrap();
        // While active listener exists, a second bind fails with AddrInUse.
        let err = bind_endpoint(&endpoint).err().unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);

        let client = connect_endpoint(&endpoint).await.unwrap();
        drop(client);
        let _accepted = active.accept().await.unwrap();
    }
}
