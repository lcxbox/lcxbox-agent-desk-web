use std::io::{Error, ErrorKind};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use tokio::net::{UnixListener, UnixStream};

pub type IpcStream = UnixStream;

pub struct IpcListener {
    listener: UnixListener,
    endpoint: String,
    euid: u32,
}

impl IpcListener {
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub async fn accept(&mut self) -> std::io::Result<IpcStream> {
        loop {
            let (stream, _) = self.listener.accept().await?;
            match verify_peer_euid(&stream, self.euid) {
                Ok(true) => return Ok(stream),
                Ok(false) => continue,
                Err(error) => {
                    log::debug!(
                        "skipping browser extension IPC peer after credential error: {error}"
                    );
                    continue;
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn verify_peer_euid(stream: &UnixStream, expected_uid: u32) -> std::io::Result<bool> {
    let cred = stream.peer_cred()?;
    Ok(cred.uid() == expected_uid)
}

#[cfg(target_os = "macos")]
fn verify_peer_euid(stream: &UnixStream, expected_uid: u32) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd as _;
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc != 0 {
        return Err(Error::last_os_error());
    }
    Ok(uid == expected_uid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn verify_peer_euid(_stream: &UnixStream, _expected_uid: u32) -> std::io::Result<bool> {
    Ok(true)
}

fn current_euid() -> u32 {
    unsafe { libc::geteuid() }
}

fn default_socket_path() -> std::io::Result<PathBuf> {
    if let Some(endpoint) = super::endpoint_from_env() {
        return Ok(PathBuf::from(endpoint));
    }
    let euid = current_euid();
    #[cfg(target_os = "linux")]
    {
        Ok(PathBuf::from(format!(
            "/run/user/{euid}/lcxbox-ad-browser.sock"
        )))
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = crate::user_home::current() {
            let candidate = PathBuf::from(home).join("Library/Caches/lcxbox-ad/b.sock");
            // macOS `sockaddr_un.sun_path` is limited to 104 bytes including NUL.
            if candidate.as_os_str().as_bytes().len() < 104 {
                return Ok(candidate);
            }
        }
        Ok(PathBuf::from(format!(
            "/private/tmp/lcxbox-ad-{euid}/b.sock"
        )))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(Error::new(
            ErrorKind::Unsupported,
            "unsupported unix target for browser extension IPC",
        ))
    }
}

fn ensure_private_parent(parent: &Path, euid: u32) -> std::io::Result<()> {
    match std::fs::symlink_metadata(parent) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {
            #[cfg(target_os = "macos")]
            if let Some(grandparent) = parent.parent()
                && !grandparent.exists()
            {
                return Err(Error::new(
                    ErrorKind::NotFound,
                    format!("parent directory does not exist: {}", grandparent.display()),
                ));
            }
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(parent) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == ErrorKind::AlreadyExists => {}
                Err(create_err) => return Err(create_err),
            }
        }
        Err(error) => return Err(error),
    }

    let meta = std::fs::symlink_metadata(parent)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("ipc parent must be a real directory: {}", parent.display()),
        ));
    }
    if meta.uid() != euid {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("ipc parent owned by unexpected uid: {}", parent.display()),
        ));
    }
    if (meta.mode() & 0o777) != 0o700 {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("ipc parent must have mode 0700: {}", parent.display()),
        ));
    }
    Ok(())
}

pub fn bind_default() -> std::io::Result<IpcListener> {
    let path = default_socket_path()?;
    bind_path(&path)
}

pub fn bind_endpoint(endpoint: &str) -> std::io::Result<IpcListener> {
    bind_path(Path::new(endpoint))
}

fn bind_path(path: &Path) -> std::io::Result<IpcListener> {
    if path.as_os_str().as_bytes().len() >= 104 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "unix domain socket path exceeds sun_path limit",
        ));
    }
    let parent = path.parent().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            "socket path has no parent directory",
        )
    })?;
    let euid = current_euid();
    ensure_private_parent(parent, euid)?;

    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
            return Err(Error::new(
                ErrorKind::AlreadyExists,
                format!("existing path is not a unix socket: {}", path.display()),
            ));
        }
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => {
                return Err(Error::new(
                    ErrorKind::AddrInUse,
                    "browser extension IPC socket is already active",
                ));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionRefused | ErrorKind::NotFound
                ) =>
            {
                std::fs::remove_file(path)?;
            }
            Err(error) => return Err(error),
        }
    }

    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(IpcListener {
        listener,
        endpoint: path.to_string_lossy().into_owned(),
        euid,
    })
}

pub async fn connect_default() -> std::io::Result<IpcStream> {
    let path = default_socket_path()?;
    connect_path(&path).await
}

pub async fn connect_endpoint(endpoint: &str) -> std::io::Result<IpcStream> {
    connect_path(Path::new(endpoint)).await
}

async fn connect_path(path: &Path) -> std::io::Result<IpcStream> {
    let euid = current_euid();
    let parent = path.parent().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            "socket path has no parent directory",
        )
    })?;
    let parent_meta = std::fs::symlink_metadata(parent)?;
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() || parent_meta.uid() != euid {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "ipc directory failed ownership check",
        ));
    }
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() || meta.uid() != euid {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "ipc socket failed ownership check",
        ));
    }
    let stream = UnixStream::connect(path).await?;
    if !verify_peer_euid(&stream, euid)? {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "ipc server peer uid mismatch",
        ));
    }
    Ok(stream)
}
