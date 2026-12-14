use super::*;
use std::ffi::CString;
use std::os::unix::{fs::MetadataExt, io::AsRawFd};

pub(super) fn controlled(parent: &OpenedFile) -> Result<(), AgentError> {
    validate(&parent.metadata)
}
fn validate(m: &std::fs::Metadata) -> Result<(), AgentError> {
    let user = unsafe { libc::geteuid() };
    if (m.uid() != user && m.uid() != 0) || (m.mode() & 0o022 != 0 && m.mode() & 0o1000 == 0) {
        return Err(refused());
    }
    Ok(())
}
pub(super) fn publish(
    parent: &File,
    name: &str,
    lease: impl FnOnce() -> Result<(), AgentError>,
    published: &mut bool,
) -> Result<OpenedFile, AgentError> {
    validate(&parent.metadata().map_err(|_| refused())?)?;
    let fd = parent.as_raw_fd();
    let leaf = CString::new(name).map_err(|_| refused())?;
    let stage = CString::new(format!(".work-{}", uuid::Uuid::new_v4())).unwrap();
    if unsafe { libc::mkdirat(fd, stage.as_ptr(), 0o700) } != 0 {
        return Err(refused());
    }
    let handle =
        open_relative_unix_with_flags(parent, &stage, libc::O_DIRECTORY).map_err(|_| refused())?;
    let metadata = handle.metadata().map_err(|_| refused())?;
    let identity = identity_from_metadata(&metadata);
    let owns_stage = || {
        open_relative_unix_with_flags(parent, &stage, libc::O_DIRECTORY)
            .and_then(|f| unix_file_identity(&f))
            .is_ok_and(|id| id == identity)
    };
    let result = lease().and_then(|_| {
        if !owns_stage() {
            return Err(refused());
        }
        #[cfg(target_os = "macos")]
        let rc =
            unsafe { libc::renameatx_np(fd, stage.as_ptr(), fd, leaf.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(target_os = "linux")]
        let rc = unsafe {
            libc::renameat2(
                fd,
                stage.as_ptr(),
                fd,
                leaf.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc != 0 {
            return Err(refused());
        }
        *published = true;
        Ok(())
    });
    if result.is_err() && owns_stage() {
        unsafe {
            libc::unlinkat(fd, stage.as_ptr(), libc::AT_REMOVEDIR);
        }
    }
    result?;
    Ok(OpenedFile {
        handle,
        metadata,
        identity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaced_stage_is_neither_published_nor_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = File::open(tmp.path()).unwrap();
        let mut published = false;
        let swap = || {
            let stage = std::fs::read_dir(tmp.path())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            std::fs::rename(&stage, tmp.path().join("original")).unwrap();
            std::fs::create_dir(&stage).unwrap();
            Ok(())
        };
        assert!(publish(&parent, "target", swap, &mut published).is_err());
        assert!(!published && !tmp.path().join("target").exists());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 2);
    }
}
