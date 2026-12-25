//! Handle-relative command restore writes on Linux and macOS. Every path
//! component is opened with `O_NOFOLLOW` beneath the root handle; content is
//! staged in the same directory and committed with one rename.
use super::super::text_recovery_context::digest;
use super::Applied;
use super::*;
use std::ffi::CString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

pub(super) struct Root(File, PathBuf);

pub(super) fn open_directory(path: &Path) -> Result<OpenedFile, AgentError> {
    open_verified(path)
}

pub(super) fn open_root(directory: &super::CommandDirectory) -> Result<Root, AgentError> {
    directory
        .handle
        .try_clone()
        .map(|file| Root(file, directory.path.clone()))
        .map_err(|cause| io_error("open the snapshot root", cause))
}

fn name(part: &str) -> std::io::Result<CString> {
    if part.is_empty() || part == "." || part == ".." || part.contains('/') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid path component",
        ));
    }
    CString::new(part)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid path"))
}

fn open_at(directory: &File, part: &str, flags: i32) -> std::io::Result<File> {
    let part = name(part)?;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            part.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Open the existing parent without following links or creating missing components.
fn parent_of<'a>(root: &Root, path: &'a str) -> std::io::Result<(File, &'a str)> {
    let Some((directory, leaf)) = path.rsplit_once('/') else {
        return Ok((root.0.try_clone()?, path));
    };
    #[cfg(target_os = "linux")]
    {
        return Ok((
            desk_file_recovery::linux::open_beneath(
                &root.0,
                std::path::Path::new(directory),
                true,
            )?,
            leaf,
        ));
    }
    #[cfg(not(target_os = "linux"))]
    {
        let root_device = root.0.metadata()?.dev();
        let mut current = root.0.try_clone()?;
        for part in directory.split('/') {
            current = open_at(&current, part, libc::O_RDONLY | libc::O_DIRECTORY)?;
            if current.metadata()?.dev() != root_device {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "directory crosses filesystem mount boundary",
                ));
            }
        }
        Ok((current, leaf))
    }
}

/// The regular single-link file at `leaf`, or `None` when nothing is there.
fn open_leaf(parent: &File, leaf: &str) -> std::io::Result<Option<File>> {
    // Pass O_NOATIME on Linux so reading under default `relatime` mounts does
    // not mutate atime and trip the metadata fence in `Matched::reopen`
    // (matching `desk_file_recovery::linux::open_text_beneath`).
    #[cfg(target_os = "linux")]
    const EXTRA_FLAGS: i32 = libc::O_NOATIME;
    #[cfg(not(target_os = "linux"))]
    const EXTRA_FLAGS: i32 = 0;

    let file = match open_at(
        parent,
        leaf,
        libc::O_RDONLY | libc::O_NONBLOCK | EXTRA_FLAGS,
    ) {
        Ok(file) => file,
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(cause) => return Err(cause),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a single-link regular file",
        ));
    }
    Ok(Some(file))
}

fn read_all(file: &File) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut handle = file.try_clone()?;
    handle.seek(SeekFrom::Start(0))?;
    handle
        .take(MAX_TEXT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds the text size limit",
        ));
    }
    Ok(bytes)
}

/// Current content of `path` beneath the root; `None` when it is absent.
pub(super) fn read(root: &Root, path: &str) -> std::io::Result<Option<ObservedFile>> {
    let (parent, leaf) = match parent_of(root, path) {
        Ok(found) => found,
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(cause) => return Err(cause),
    };
    open_leaf(&parent, leaf)?
        .map(|file| {
            let stat = file.metadata()?;
            #[cfg(target_os = "linux")]
            desk_file_recovery::linux::validate_source(&file)?;
            let mut metadata = serde_json::to_value(
                desk_file_recovery::SnapshotAttributes::capture(&parent, &file)?,
            )?;
            #[cfg(target_os = "linux")]
            let native = desk_file_recovery::linux::capture_metadata(&file, path)?;
            #[cfg(target_os = "macos")]
            let native = desk_file_recovery::macos::capture_metadata(&file, path)?;
            metadata["native"] = serde_json::from_slice(&native)?;
            let observed = ObservedFile {
                bytes: read_all(&file)?,
                identity: identity_from_metadata(&stat),
                metadata: Some(serde_json::to_vec(&metadata)?),
            };
            if observed.identity != unix_file_identity(&file)? {
                return Err(std::io::Error::other("restore source changed"));
            }
            Ok(observed)
        })
        .transpose()
}

/// Whether `leaf` still names the file behind `file`.
fn names(parent: &File, leaf: &str, file: &File) -> bool {
    let Ok(Some(current)) = open_leaf(parent, leaf) else {
        return false;
    };
    match (current.metadata(), file.metadata()) {
        (Ok(current), Ok(file)) => current.dev() == file.dev() && current.ino() == file.ino(),
        _ => false,
    }
}

fn parent_version(directory: &File) -> std::io::Result<(u64, u64, u32, u32, u32, i64, i64)> {
    let m = directory.metadata()?;
    Ok((
        m.dev(),
        m.ino(),
        m.uid(),
        m.gid(),
        m.mode(),
        m.ctime(),
        m.ctime_nsec(),
    ))
}

struct Stage<'a> {
    parent: &'a File,
    directory: File,
}

impl<'a> Stage<'a> {
    fn create(
        parent: &'a File,
        path: &Path,
        source: Option<&File>,
        publication: &mut super::Publication<'_>,
    ) -> std::io::Result<Self> {
        let component = publication.stage;
        let stat = parent.metadata()?;
        let original = source
            .map(File::metadata)
            .transpose()?
            .map_or(0, |m| m.ino());
        let plan = desk_file_recovery::TransactionPlan::unix(
            path.to_str()
                .ok_or_else(|| std::io::Error::other("unsupported parent path"))?,
            stat.dev(),
            stat.ino(),
            original,
        )?;
        publication.vault.plan_restore_stage(
            publication.scope,
            publication.id,
            publication.member,
            plan,
        )?;
        let part = name(component)?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), part.as_ptr(), 0o700) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let directory = open_at(parent, component, libc::O_RDONLY | libc::O_DIRECTORY)?;
        publication.vault.register_transaction(
            publication.scope,
            publication.id,
            directory.metadata()?.ino(),
            None,
        )?;
        let stage = Self { parent, directory };
        let attrs = desk_file_recovery::SnapshotAttributes::capture(parent, &stage.directory)?;
        if attrs.mode != 0o700
            || attrs.uid != unsafe { libc::geteuid() }
            || attrs.extended_acl != Some(false)
        {
            return Err(std::io::Error::other("cannot isolate staged content"));
        }
        Ok(stage)
    }

    fn write(
        &self,
        content: &[u8],
        source: Option<&File>,
        saved: Option<&desk_file_recovery::SnapshotAttributes>,
        publication: &mut super::Publication<'_>,
    ) -> std::io::Result<File> {
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                c"replacement".as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut staged = unsafe { File::from_raw_fd(fd) };
        publication.vault.register_transaction(
            publication.scope,
            publication.id,
            self.directory.metadata()?.ino(),
            Some(staged.metadata()?.ino()),
        )?;
        staged.write_all(content)?;
        match source {
            Some(file) => {
                #[cfg(target_os = "linux")]
                desk_file_recovery::linux::copy_metadata(file, &staged)?;
                #[cfg(target_os = "macos")]
                {
                    if unsafe {
                        libc::fcopyfile(
                            file.as_raw_fd(),
                            fd,
                            std::ptr::null_mut(),
                            libc::COPYFILE_METADATA,
                        )
                    } != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    staged.set_modified(std::time::SystemTime::now())?;
                    let stat = file.metadata()?;
                    if stat.mode() & 0o7000 != 0
                        || staged.metadata()?.uid() != stat.uid()
                        || staged.metadata()?.gid() != stat.gid()
                    {
                        return Err(std::io::Error::other("cannot preserve current permissions"));
                    }
                }
            }
            None => {
                let saved = saved.ok_or_else(|| std::io::Error::other("missing permissions"))?;
                let observed =
                    desk_file_recovery::SnapshotAttributes::capture(self.parent, &staged)?;
                if saved.extended_acl != Some(false)
                    || observed.extended_acl != Some(false)
                    || saved.uid != observed.uid
                    || saved.gid != observed.gid
                {
                    return Err(std::io::Error::other("cannot recreate protected file"));
                }
                staged.set_permissions(std::fs::Permissions::from_mode(saved.mode & 0o777))?;
                if &desk_file_recovery::SnapshotAttributes::capture(self.parent, &staged)? != saved
                {
                    return Err(std::io::Error::other("recreated permissions differ"));
                }
            }
        }
        staged.sync_all()?;
        Ok(staged)
    }

    fn publish(&self, leaf: &str, replace: bool) -> std::io::Result<()> {
        let to = name(leaf)?;
        let from = c"replacement".as_ptr();
        let src = self.directory.as_raw_fd();
        let dst = self.parent.as_raw_fd();
        let result = unsafe {
            if replace {
                #[cfg(target_os = "macos")]
                {
                    libc::renameatx_np(src, from, dst, to.as_ptr(), libc::RENAME_SWAP)
                }
                #[cfg(target_os = "linux")]
                {
                    libc::renameat2(src, from, dst, to.as_ptr(), libc::RENAME_EXCHANGE)
                }
            } else {
                #[cfg(target_os = "macos")]
                {
                    libc::renameatx_np(src, from, dst, to.as_ptr(), libc::RENAME_EXCL)
                }
                #[cfg(target_os = "linux")]
                {
                    libc::renameat2(src, from, dst, to.as_ptr(), libc::RENAME_NOREPLACE)
                }
            }
        };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

pub(super) fn apply(
    root: &Root,
    path: &str,
    expected: Option<&str>,
    observed: Option<&ObservedFile>,
    content: Option<&[u8]>,
    metadata: Option<&[u8]>,
    mut publication: super::Publication<'_>,
) -> Applied {
    let Ok((parent, leaf)) = parent_of(root, path) else {
        return Applied::Conflict;
    };
    let Ok(current) = open_leaf(&parent, leaf) else {
        return Applied::Conflict;
    };
    if current.is_some() != expected.is_some() {
        return Applied::Conflict;
    }
    let saved = metadata
        .and_then(|v| serde_json::from_slice::<desk_file_recovery::SnapshotAttributes>(v).ok());
    if current.is_none()
        && !saved
            .as_ref()
            .is_some_and(|s| s.same_parent(&parent) && s.extended_acl == Some(false))
    {
        return Applied::Conflict;
    }
    let matches_approved = |file: &File| {
        read_all(file).is_ok_and(|bytes| Some(digest(&bytes).as_str()) == expected)
            && observed.is_some_and(|v| unix_file_identity(file).as_ref().ok() == Some(&v.identity))
            && names(&parent, leaf, file)
    };
    let destination = root.1.join(path);
    let Some(location) = destination.parent() else {
        return Applied::Conflict;
    };
    let Ok(stage) = Stage::create(&parent, location, current.as_ref(), &mut publication) else {
        return Applied::NotStarted;
    };
    let applied = if let Some(content) = content {
        let Ok(version) = parent_version(&parent) else {
            return Applied::NotStarted;
        };
        let Ok(staged) = stage.write(content, current.as_ref(), saved.as_ref(), &mut publication)
        else {
            return Applied::NotStarted;
        };
        if current.as_ref().is_some_and(|file| !matches_approved(file))
            || !names(&stage.directory, "replacement", &staged)
            || parent_of(root, path)
                .and_then(|(dir, _)| parent_version(&dir))
                .ok()
                != Some(version)
        {
            return Applied::Conflict;
        }
        if (publication.authorize)().is_err() {
            return Applied::NotStarted;
        }
        stage.publish(leaf, current.is_some())
    } else if current.as_ref().is_some_and(matches_approved) {
        if (publication.authorize)().is_err() {
            return Applied::NotStarted;
        }
        let Ok(leaf) = name(leaf) else {
            return Applied::Conflict;
        };
        let source = parent.as_raw_fd();
        let target = stage.directory.as_raw_fd();
        let moved = unsafe {
            #[cfg(target_os = "macos")]
            {
                libc::renameatx_np(
                    source,
                    leaf.as_ptr(),
                    target,
                    c"original".as_ptr(),
                    libc::RENAME_EXCL,
                )
            }
            #[cfg(target_os = "linux")]
            {
                libc::renameat2(
                    source,
                    leaf.as_ptr(),
                    target,
                    c"original".as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            }
        };
        if moved == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    } else {
        return Applied::Conflict;
    };
    match applied {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Applied::Conflict,
        Err(_) => Applied::NotStarted,
        Ok(())
            if current.as_ref().is_some_and(|file| {
                !names(
                    &stage.directory,
                    if content.is_some() {
                        "replacement"
                    } else {
                        "original"
                    },
                    file,
                )
            }) =>
        {
            Applied::Unknown
        }
        Ok(()) if parent.sync_all().is_err() || stage.directory.sync_all().is_err() => {
            Applied::Unknown
        }
        Ok(()) => Applied::Done,
    }
}
