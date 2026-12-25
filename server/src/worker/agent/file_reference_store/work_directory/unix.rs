use super::*;
use std::ffi::{CStr, CString};
use std::os::unix::{fs::MetadataExt, io::AsRawFd};

pub(super) fn controlled(parent: &OpenedFile) -> Result<(), AgentError> {
    validate(&parent.metadata)
}

fn validate(m: &std::fs::Metadata) -> Result<(), AgentError> {
    let user = unsafe { libc::geteuid() };
    if m.uid() != user && m.uid() != 0 {
        return Err(refused());
    }
    if m.mode() & 0o1000 != 0 {
        return Ok(());
    }
    if m.mode() & 0o002 != 0 {
        return Err(refused());
    }
    if m.mode() & 0o020 != 0 && !(m.uid() == user && is_private_user_group(user, m.gid())) {
        return Err(refused());
    }
    Ok(())
}

fn group_members_only_owner(owner: &[u8], members: &[&[u8]]) -> bool {
    members.iter().all(|member| *member == owner)
}

/// Returns whether `gid` is the calling user's sole private primary group
/// (matching Linux user-private-group layouts where `umask 0002` creates `0775`
/// directories). Fails closed on any lookup error or extra group member.
fn is_private_user_group(uid: libc::uid_t, gid: libc::gid_t) -> bool {
    const MAX_BUF: usize = 64 * 1024;
    if gid != unsafe { libc::getegid() } {
        return false;
    }

    let mut pw_buf = vec![0 as libc::c_char; 1024];
    let pw_name = loop {
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                pw_buf.as_mut_ptr(),
                pw_buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && pw_buf.len() < MAX_BUF {
            pw_buf.resize((pw_buf.len() * 2).min(MAX_BUF), 0);
            continue;
        }
        if rc != 0 || result.is_null() {
            return false;
        }
        let pwd = unsafe { pwd.assume_init() };
        if pwd.pw_gid != gid || pwd.pw_name.is_null() {
            return false;
        }
        break unsafe { CStr::from_ptr(pwd.pw_name) }.to_bytes().to_vec();
    };

    let mut gr_buf = vec![0 as libc::c_char; 1024];
    loop {
        let mut grp = std::mem::MaybeUninit::<libc::group>::uninit();
        let mut result = std::ptr::null_mut();
        let rc = unsafe {
            libc::getgrgid_r(
                gid,
                grp.as_mut_ptr(),
                gr_buf.as_mut_ptr(),
                gr_buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && gr_buf.len() < MAX_BUF {
            gr_buf.resize((gr_buf.len() * 2).min(MAX_BUF), 0);
            continue;
        }
        if rc != 0 || result.is_null() {
            return false;
        }
        let grp = unsafe { grp.assume_init() };
        if grp.gr_name.is_null() || unsafe { CStr::from_ptr(grp.gr_name) }.to_bytes() != pw_name {
            return false;
        }
        let mut members = Vec::new();
        if !grp.gr_mem.is_null() {
            let mut ptr = grp.gr_mem;
            while !unsafe { *ptr }.is_null() {
                members.push(unsafe { CStr::from_ptr(*ptr) }.to_bytes());
                ptr = unsafe { ptr.add(1) };
            }
        }
        return group_members_only_owner(&pw_name, &members);
    }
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

    #[test]
    fn group_members_helper_accepts_only_owner() {
        assert!(group_members_only_owner(b"alice", &[]));
        assert!(group_members_only_owner(b"alice", &[b"alice"]));
        assert!(!group_members_only_owner(b"alice", &[b"bob"]));
        assert!(!group_members_only_owner(b"alice", &[b"alice", b"bob"]));
    }

    #[test]
    fn validate_enforces_sticky_world_and_private_group_modes() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("target");
        std::fs::create_dir(&dir).unwrap();
        let set_and_validate = |mode: u32| {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            let meta = std::fs::metadata(&dir).unwrap();
            validate(&meta)
        };
        assert!(set_and_validate(0o700).is_ok());
        assert!(set_and_validate(0o755).is_ok());
        assert!(set_and_validate(0o1777).is_ok());
        assert!(set_and_validate(0o777).is_err());
        let expected_private_group =
            is_private_user_group(unsafe { libc::geteuid() }, unsafe { libc::getegid() });
        let group_writable = set_and_validate(0o775);
        assert_eq!(group_writable.is_ok(), expected_private_group);
    }
}
