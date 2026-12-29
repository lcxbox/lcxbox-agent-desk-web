use std::ffi::c_void;
use std::io::{Error, ErrorKind};
use std::os::windows::ffi::OsStrExt as _;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows::Win32::Foundation::{ERROR_PIPE_BUSY, FALSE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_core::PCWSTR;

pub enum IpcStream {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

impl AsyncRead for IpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Self::Client(pipe) => Pin::new(pipe).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_write(cx, buf),
            Self::Client(pipe) => Pin::new(pipe).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_flush(cx),
            Self::Client(pipe) => Pin::new(pipe).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_shutdown(cx),
            Self::Client(pipe) => Pin::new(pipe).poll_shutdown(cx),
        }
    }
}

pub struct IpcListener {
    endpoint: String,
    sddl: String,
    current: NamedPipeServer,
}

impl IpcListener {
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub async fn accept(&mut self) -> std::io::Result<IpcStream> {
        self.current.connect().await?;
        let next = create_pipe_instance(&self.endpoint, &self.sddl, false)?;
        let connected = std::mem::replace(&mut self.current, next);
        Ok(IpcStream::Server(connected))
    }
}

fn default_pipe_name_and_sid() -> std::io::Result<(String, String)> {
    let sid = crate::daemon::pipe_security::query_current_process_user_sid()?;
    let endpoint = super::endpoint_from_env()
        .unwrap_or_else(|| format!(r"\\.\pipe\lcxbox-agent-desk-browser-{sid}"));
    Ok((endpoint, sid))
}

fn build_browser_pipe_sddl(user_sid: &str) -> String {
    format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})S:(ML;;NW;;;ME)")
}

fn create_pipe_instance(
    endpoint: &str,
    sddl: &str,
    first: bool,
) -> std::io::Result<NamedPipeServer> {
    let wide: Vec<u16> = std::ffi::OsStr::new(sddl)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide.as_ptr()),
            1,
            &mut descriptor,
            None,
        )
        .map_err(|error| Error::other(format!("invalid pipe SDDL: {error}")))?;
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.cast::<c_void>(),
            bInheritHandle: FALSE,
        };
        let result = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                endpoint,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
            );
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        result
    }
}

pub fn bind_default() -> std::io::Result<IpcListener> {
    let (endpoint, sid) = default_pipe_name_and_sid()?;
    let sddl = build_browser_pipe_sddl(&sid);
    let current = create_pipe_instance(&endpoint, &sddl, true)?;
    Ok(IpcListener {
        endpoint,
        sddl,
        current,
    })
}

pub fn bind_endpoint(endpoint: &str) -> std::io::Result<IpcListener> {
    let (_, sid) = default_pipe_name_and_sid()?;
    let sddl = build_browser_pipe_sddl(&sid);
    let current = create_pipe_instance(endpoint, &sddl, true)?;
    Ok(IpcListener {
        endpoint: endpoint.to_owned(),
        sddl,
        current,
    })
}

pub async fn connect_default() -> std::io::Result<IpcStream> {
    let (endpoint, _) = default_pipe_name_and_sid()?;
    connect_endpoint(&endpoint).await
}

fn verify_server_identity(client: &NamedPipeClient) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    let expected_sid = crate::daemon::pipe_security::query_current_process_user_sid()?;
    let mut pid = 0u32;
    unsafe { GetNamedPipeServerProcessId(HANDLE(client.as_raw_handle()), &mut pid) }.map_err(
        |error| {
            Error::new(
                ErrorKind::PermissionDenied,
                format!("pipe server pid: {error}"),
            )
        },
    )?;
    let handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map_err(|error| {
            Error::new(
                ErrorKind::PermissionDenied,
                format!("pipe server open: {error}"),
            )
        })?;
    let _owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let (sid, elevated) = crate::daemon::local_access_control_transport::windows_token_identity(
        handle,
    )
    .map_err(|error| {
        Error::new(
            ErrorKind::PermissionDenied,
            format!("pipe server identity: {error}"),
        )
    })?;
    if elevated || sid == "S-1-5-18" || sid == expected_sid {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::PermissionDenied,
            "unexpected browser bridge pipe server identity",
        ))
    }
}

pub async fn connect_endpoint(endpoint: &str) -> std::io::Result<IpcStream> {
    use windows::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
    let started = std::time::Instant::now();
    loop {
        match ClientOptions::new()
            .security_qos_flags(SECURITY_IDENTIFICATION.0)
            .open(endpoint)
        {
            Ok(client) => {
                verify_server_identity(&client)?;
                return Ok(IpcStream::Client(client));
            }
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                if started.elapsed() >= std::time::Duration::from_secs(3) {
                    return Err(Error::new(ErrorKind::TimedOut, "named pipe busy timeout"));
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(error) => return Err(error),
        }
    }
}
