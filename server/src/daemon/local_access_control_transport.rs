use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use desk_utils::host_data_paths::HostDataPaths;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::local_access_control::{
    HostAccessControlAction, LocalAccessAuthChallenge, LocalAccessAuthChallengeRequest,
    LocalAccessControlRequest, LocalAccessControlResult, LocalAccessControlService, LocalAuthProof,
    VerifiedLocalPeer, elevated_proof_signature,
};
use crate::host_control::HostRemoteAccessStatus;

const MAX_FRAME_BYTES: usize = 1024 * 1024;
#[cfg(target_os = "windows")]
pub const LOCAL_ACCESS_CONTROL_ENDPOINT: &str = r"\\.\pipe\lcxbox-agent-desk-local-access-control";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NativeLocalAccessRequest {
    Status,
    Challenge(LocalAccessAuthChallengeRequest),
    Execute(LocalAccessControlRequest),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NativeLocalAccessResponse {
    Status { status: HostRemoteAccessStatus },
    Challenge { challenge: LocalAccessAuthChallenge },
    Result { result: LocalAccessControlResult },
    Error { message: String },
}

pub fn endpoint_for_paths(paths: &HostDataPaths) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let _ = paths;
        PathBuf::from(LOCAL_ACCESS_CONTROL_ENDPOINT)
    }
    #[cfg(not(target_os = "windows"))]
    {
        paths
            .local_access_endpoint()
            .expect("non-Windows host paths must have a local-access endpoint")
            .to_path_buf()
    }
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<NativeLocalAccessRequest> {
    let len = reader.read_u32_le().await? as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        bail!("invalid local-access frame length");
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).context("invalid local-access request")
}

async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &NativeLocalAccessResponse,
) -> Result<()> {
    let bytes = serde_json::to_vec(response)?;
    writer.write_u32_le(bytes.len() as u32).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_request<W: AsyncWrite + Unpin>(
    writer: &mut W,
    request: &NativeLocalAccessRequest,
) -> Result<()> {
    let bytes = serde_json::to_vec(request)?;
    writer.write_u32_le(bytes.len() as u32).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_response<R: AsyncRead + Unpin>(reader: &mut R) -> Result<NativeLocalAccessResponse> {
    let len = reader.read_u32_le().await? as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        bail!("invalid local-access response length");
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).context("invalid local-access response")
}

async fn handle_connection<S>(
    mut stream: S,
    peer: VerifiedLocalPeer,
    service: Arc<LocalAccessControlService>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let request = match read_frame(&mut stream).await {
            Ok(request) => request,
            Err(error) if is_disconnect(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        let response = match request {
            NativeLocalAccessRequest::Status => NativeLocalAccessResponse::Status {
                status: service.status(),
            },
            NativeLocalAccessRequest::Challenge(request) => {
                match service.issue_challenge(&peer, request) {
                    Ok(challenge) => NativeLocalAccessResponse::Challenge { challenge },
                    Err(error) => NativeLocalAccessResponse::Error {
                        message: error.to_string(),
                    },
                }
            }
            NativeLocalAccessRequest::Execute(request) => {
                match service.execute(&peer, request).await {
                    Ok(result) => NativeLocalAccessResponse::Result { result },
                    Err(error) => NativeLocalAccessResponse::Error {
                        message: error.to_string(),
                    },
                }
            }
        };
        write_response(&mut stream, &response).await?;
    }
}

fn is_disconnect(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
        )
    })
}

fn executable_is_from_installation(path: &Path) -> bool {
    let Ok(client) = path.canonicalize() else {
        return false;
    };
    let Ok(daemon) = std::env::current_exe().and_then(|path| path.canonicalize()) else {
        return false;
    };
    if client.parent() != daemon.parent() {
        return false;
    }
    let name = client
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "lcxbox-agent-desk-server"
            | "lcxbox-agent-desk-server.exe"
            | "lcxbox-agent-desk-tauri"
            | "lcxbox-agent-desk-tauri.exe"
    )
}

#[cfg(target_os = "windows")]
pub async fn serve(_endpoint: PathBuf, service: Arc<LocalAccessControlService>) -> Result<()> {
    loop {
        let session_id = super::session_monitor::get_active_session_id();
        let session_sid = match super::pipe_security::query_session_user_sid(session_id) {
            Ok(sid) => sid,
            Err(error) => {
                log::warn!("failed to resolve active-session SID for local-access pipe: {error}");
                None
            }
        };
        let daemon_sid = if session_sid.is_none() {
            match super::pipe_security::query_current_process_user_sid() {
                Ok(sid) => Some(sid),
                Err(error) => {
                    log::warn!(
                        "failed to resolve daemon user SID for local-access pipe fallback: {error}"
                    );
                    None
                }
            }
        } else {
            None
        };
        let allowed_sid = choose_local_access_user_sid(session_sid, daemon_sid);
        let sddl = super::pipe_security::build_pipe_sddl(allowed_sid.as_deref());
        let server = create_windows_pipe(LOCAL_ACCESS_CONTROL_ENDPOINT, &sddl, false)?;
        if let Err(error) = server.connect().await {
            log::warn!("local-access named-pipe connect failed: {error:#}");
            continue;
        }
        let peer = match windows_peer(&server) {
            Ok(peer) => peer,
            Err(error) => {
                log::warn!("local-access named-pipe peer verification failed: {error:#}");
                continue;
            }
        };
        let service = service.clone();
        actix_web::rt::spawn(async move {
            if let Err(error) = handle_connection(server, peer, service).await {
                log::warn!("local-access named-pipe client failed: {error:#}");
            }
        });
    }
}

#[cfg(any(target_os = "windows", test))]
fn choose_local_access_user_sid(
    session_sid: Option<String>,
    daemon_sid: Option<String>,
) -> Option<String> {
    session_sid.or(daemon_sid)
}

#[cfg(target_os = "windows")]
pub(crate) fn create_windows_pipe(
    endpoint: &str,
    sddl: &str,
    first: bool,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows::Win32::Foundation::{FALSE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_core::PCWSTR;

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
        )?;
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: FALSE,
        };
        let result = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                endpoint,
                &mut attributes as *mut _ as *mut c_void,
            );
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        Ok(result?)
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn windows_peer(
    pipe: &tokio::net::windows::named_pipe::NamedPipeServer,
) -> Result<VerifiedLocalPeer> {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_core::PWSTR;

    let pipe_handle = HANDLE(pipe.as_raw_handle());
    let mut pid = 0u32;
    unsafe { GetNamedPipeClientProcessId(pipe_handle, &mut pid)? };
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? };
    let _owned_process = unsafe {
        <std::os::windows::io::OwnedHandle as std::os::windows::io::FromRawHandle>::from_raw_handle(
            process.0,
        )
    };
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process,
            Default::default(),
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )?;
    }
    let executable_path = PathBuf::from(String::from_utf16(&path[..len as usize])?);
    let (user_id, elevated) = windows_token_identity(process)?;
    Ok(VerifiedLocalPeer::from_native_transport(
        pid,
        user_id,
        executable_path.clone(),
        elevated,
        executable_is_from_installation(&executable_path),
    ))
}

#[cfg(target_os = "windows")]
pub(crate) fn windows_token_identity(
    process: windows::Win32::Foundation::HANDLE,
) -> Result<(String, bool)> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
    };
    use windows::Win32::System::Threading::OpenProcessToken;
    use windows_core::PWSTR;

    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    let result = (|| -> Result<(String, bool)> {
        let mut needed = 0u32;
        unsafe {
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        }
        let mut buffer = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr() as *mut c_void),
                needed,
                &mut needed,
            )?;
        }
        let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
        let mut sid = PWSTR::null();
        unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid)? };
        let user_id = unsafe { sid.to_string()? };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sid.0 as *mut _)));
        }

        let mut elevation = TOKEN_ELEVATION::default();
        let mut elevation_size = std::mem::size_of::<TOKEN_ELEVATION>() as u32;
        unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elevation as *mut _ as *mut c_void),
                elevation_size,
                &mut elevation_size,
            )?;
        }
        Ok((user_id, elevation.TokenIsElevated != 0))
    })();
    unsafe {
        let _ = CloseHandle(token);
    }
    result
}

#[cfg(unix)]
pub async fn serve(endpoint: PathBuf, service: Arc<LocalAccessControlService>) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    use tokio::net::UnixListener;

    let parent = endpoint
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;
    // Bind inside a dedicated 0o700 staging directory, chmod the socket 0o600,
    // and atomically rename into place. Never mutate `parent`'s permissions
    // because system `runtime_root` is intentionally 0o711 for non-root workers.
    struct StagingDir(PathBuf);
    impl Drop for StagingDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let staging_path = parent.join(format!(".s{}", &tag[..6]));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&staging_path)?;
    let _staging = StagingDir(staging_path.clone());
    let staged = staging_path.join("s");
    let listener = UnixListener::bind(&staged)?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&staged, &endpoint)?;
    drop(_staging);
    loop {
        let (stream, _) = listener.accept().await?;
        let credentials = match stream.peer_cred() {
            Ok(creds) => creds,
            Err(error) => {
                log::warn!("local-access unix peer_cred failed: {error:#}");
                continue;
            }
        };
        let Some(pid) = credentials.pid().and_then(|pid| u32::try_from(pid).ok()) else {
            log::warn!("local-access peer pid unavailable");
            continue;
        };
        let uid = credentials.uid();
        let executable_path = match unix_executable_path(pid) {
            Ok(path) => path,
            Err(error) => {
                log::warn!(
                    "local-access unix peer executable lookup failed (pid={pid}): {error:#}"
                );
                continue;
            }
        };
        let peer = VerifiedLocalPeer::from_native_transport(
            pid,
            uid.to_string(),
            executable_path.clone(),
            uid == 0,
            executable_is_from_installation(&executable_path),
        );
        let service = service.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_connection(stream, peer, service).await {
                log::warn!("local-access unix client failed: {error:#}");
            }
        });
    }
}

#[cfg(target_os = "linux")]
fn unix_executable_path(pid: u32) -> Result<PathBuf> {
    Ok(std::fs::read_link(format!("/proc/{pid}/exe"))?)
}

#[cfg(target_os = "macos")]
fn unix_executable_path(pid: u32) -> Result<PathBuf> {
    libproc::libproc::proc_pid::pidpath(pid as i32)
        .map(PathBuf::from)
        .map_err(anyhow::Error::msg)
}

pub async fn execute_native(
    endpoint: &Path,
    request_id: String,
    action: HostAccessControlAction,
) -> Result<LocalAccessControlResult> {
    #[cfg(target_os = "windows")]
    let mut stream = tokio::net::windows::named_pipe::ClientOptions::new()
        .open(endpoint.to_string_lossy().as_ref())?;
    #[cfg(unix)]
    let mut stream = tokio::net::UnixStream::connect(endpoint).await?;

    let auth_proof = if let HostAccessControlAction::Unlock { expected_version } = action {
        write_request(
            &mut stream,
            &NativeLocalAccessRequest::Challenge(LocalAccessAuthChallengeRequest {
                request_id: request_id.clone(),
                action: HostAccessControlAction::Unlock { expected_version },
                expected_version,
            }),
        )
        .await?;
        let challenge = match read_response(&mut stream).await? {
            NativeLocalAccessResponse::Challenge { challenge } => challenge,
            NativeLocalAccessResponse::Error { message } => bail!(message),
            _ => bail!("unexpected local-access challenge response"),
        };
        Some(LocalAuthProof {
            nonce: challenge.nonce.clone(),
            action_digest: challenge.action_digest,
            signature: elevated_proof_signature(&challenge),
        })
    } else {
        None
    };

    write_request(
        &mut stream,
        &NativeLocalAccessRequest::Execute(LocalAccessControlRequest {
            request_id,
            action,
            auth_proof,
        }),
    )
    .await?;
    match read_response(&mut stream).await? {
        NativeLocalAccessResponse::Result { result } => Ok(result),
        NativeLocalAccessResponse::Error { message } => bail!(message),
        _ => bail!("unexpected local-access result response"),
    }
}

pub async fn query_native(endpoint: &Path) -> Result<HostRemoteAccessStatus> {
    #[cfg(target_os = "windows")]
    let mut stream = tokio::net::windows::named_pipe::ClientOptions::new()
        .open(endpoint.to_string_lossy().as_ref())?;
    #[cfg(unix)]
    let mut stream = tokio::net::UnixStream::connect(endpoint).await?;
    write_request(&mut stream, &NativeLocalAccessRequest::Status).await?;
    match read_response(&mut stream).await? {
        NativeLocalAccessResponse::Status { status } => Ok(status),
        NativeLocalAccessResponse::Error { message } => bail!(message),
        _ => bail!("unexpected local-access status response"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_protocol_round_trips_without_verified_peer_fields() {
        let request = NativeLocalAccessRequest::Execute(LocalAccessControlRequest {
            request_id: "lock-1".into(),
            action: HostAccessControlAction::LockAll,
            auth_proof: None,
        });
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("lock_all"));
        assert!(!json.contains("protected_executable"));
        assert!(!json.contains("elevated"));
    }

    #[test]
    fn local_access_acl_prefers_session_sid_and_falls_back_to_daemon_user() {
        assert_eq!(
            choose_local_access_user_sid(Some("session".into()), Some("daemon".into())),
            Some("session".into())
        );
        assert_eq!(
            choose_local_access_user_sid(None, Some("daemon".into())),
            Some("daemon".into())
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_current_process_executable_path_resolves() {
        let path = unix_executable_path(std::process::id()).unwrap();

        assert!(path.is_absolute());
        assert!(path.file_name().is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_serve_preserves_parent_mode_and_survives_peer_disconnect() {
        use crate::daemon::local_access_control::{
            LocalAccessAuthChallenge, LocalAuthProof, LocalUserAuthenticator, VerifiedLocalPeer,
        };
        use crate::daemon::remote_access::{
            RemoteAccessCoordinator, RemoteAccessGate, RemoteAccessState, RemoteAccessStateStore,
        };
        use crate::host_control::HostControlHub;
        use std::os::unix::fs::PermissionsExt as _;

        struct NoopAuthenticator;

        #[async_trait::async_trait]
        impl LocalUserAuthenticator for NoopAuthenticator {
            async fn verify(
                &self,
                _peer: &VerifiedLocalPeer,
                _challenge: &LocalAccessAuthChallenge,
                _proof: &LocalAuthProof,
            ) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("runtime");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o711)).unwrap();
        let endpoint = parent.join("remote-access-control.sock");
        let store = RemoteAccessStateStore::new(dir.path().join("remote-access-state.toml"));
        let initial = RemoteAccessState::unlocked(1);
        store.persist(&initial).unwrap();
        let hub = HostControlHub::new_local();
        let coordinator = Arc::new(RemoteAccessCoordinator::new(
            store,
            RemoteAccessGate::new(initial),
            hub.host_activity(),
        ));
        let service = Arc::new(LocalAccessControlService::new(
            coordinator,
            Arc::new(NoopAuthenticator),
        ));
        let task = tokio::spawn(serve(endpoint.clone(), service));
        for _ in 0..50 {
            if endpoint.exists() || task.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        if task.is_finished() {
            panic!("serve exited early: {:?}", task.await);
        }
        assert!(endpoint.exists());
        let parent_mode = std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(parent_mode, 0o711, "parent directory mode must not change");
        let sock_mode = std::fs::metadata(&endpoint).unwrap().permissions().mode() & 0o777;
        assert_eq!(sock_mode, 0o600, "socket must be 0o600");

        // An immediate client connect + drop must not kill the accept loop.
        let s1 = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
        drop(s1);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!task.is_finished(), "listener loop must stay alive");
        let s2 = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
        drop(s2);
        task.abort();
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn portable_user_can_open_local_access_pipe() {
        use tokio::net::windows::named_pipe::ClientOptions;

        let sid = super::super::pipe_security::query_current_process_user_sid().unwrap();
        let sddl = super::super::pipe_security::build_pipe_sddl(Some(&sid));
        let endpoint = format!(
            r"\\.\pipe\lcxbox-agent-desk-local-access-control-test-{}",
            uuid::Uuid::new_v4()
        );
        let server = create_windows_pipe(&endpoint, &sddl, false).unwrap();
        let client_endpoint = endpoint.clone();
        let client =
            tokio::task::spawn_blocking(move || ClientOptions::new().open(client_endpoint));

        server.connect().await.unwrap();
        let client = client.await.unwrap().unwrap();
        drop(client);
    }
}
