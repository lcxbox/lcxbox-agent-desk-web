//! Windows artifact publication and effect-aware failure classification.
use super::*;

pub use super::office_publish::PublishFailure;
use super::office_publish::publish;
#[cfg(test)]
use super::office_publish::{publish_docx, publish_pptx};
pub fn create_binary_artifact(
    directory: &ObjectRef,
    file_name: &str,
    bytes: &[u8],
) -> Result<CreatedTextArtifact, AgentError> {
    publish_artifact(directory, file_name, bytes).map_err(PublishFailure::into_error)
}

pub(crate) fn publish_artifact(
    directory: &ObjectRef,
    file_name: &str,
    bytes: &[u8],
) -> Result<CreatedTextArtifact, PublishFailure> {
    publish(directory, file_name, bytes, 4 * 1024 * 1024, 200, || Ok(()))
}

pub(crate) fn publish_document(
    directory: &ObjectRef,
    file_name: &str,
    bytes: &[u8],
) -> Result<CreatedTextArtifact, PublishFailure> {
    publish(
        directory,
        file_name,
        bytes,
        32 * 1024 * 1024,
        200,
        || Ok(()),
    )
}

/// Create relative to the selected directory. Keep the readback handle pinned
/// until durable reference issuance has checked the reopened full file identity.
pub(super) fn publish_inner(
    directory: &ObjectRef,
    file_name: &str,
    content_bytes: &[u8],
    max_bytes: usize,
    max_name_bytes: usize,
    created_effect: &mut bool,
    claim: impl FnOnce() -> Result<(), AgentError>,
) -> Result<CreatedTextArtifact, AgentError> {
    use anyhow::{Context, anyhow, bail};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
        FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT, FILE_WRITE_THROUGH,
        FileRenameInformation, NTCREATEFILE_CREATE_DISPOSITION, NtCreateFile, NtSetInformationFile,
    };
    use windows::Win32::Foundation::{
        HANDLE, OBJ_CASE_INSENSITIVE, STATUS_SUCCESS, UNICODE_STRING,
    };
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_INFO, FILE_GENERIC_READ,
        FILE_GENERIC_WRITE, FILE_ID_INFO, FILE_SHARE_READ, FileDispositionInfo, FileIdInfo,
        GetFileInformationByHandleEx, SYNCHRONIZE, SetFileInformationByHandle,
    };
    use windows::Win32::System::IO::IO_STATUS_BLOCK;
    use windows::core::PWSTR;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Identity {
        volume_serial: u64,
        file_id: [u8; 16],
    }

    fn identity(handle: &File) -> anyhow::Result<Identity> {
        let mut information = FILE_ID_INFO::default();
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(handle.as_raw_handle()),
                FileIdInfo,
                std::ptr::addr_of_mut!(information).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
            .context("read handle file identity")?;
        }
        Ok(Identity {
            volume_serial: information.VolumeSerialNumber,
            file_id: information.FileId.Identifier,
        })
    }

    fn validate_name(name: &str, max_bytes: usize) -> anyhow::Result<()> {
        if is_artifact_stage(name)
            || name.is_empty()
            || name.len() > max_bytes
            || matches!(name, "." | "..")
            || name.ends_with(['.', ' '])
            || name
                .chars()
                .any(|character| character.is_control() || "\\/:*?\"<>|".contains(character))
        {
            bail!("artifact name is not one safe Windows leaf component");
        }
        Ok(())
    }

    fn relative_file(
        root: &File,
        name: &str,
        disposition: NTCREATEFILE_CREATE_DISPOSITION,
    ) -> anyhow::Result<File> {
        let mut utf16 = name.encode_utf16().collect::<Vec<_>>();
        let byte_len = utf16
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .and_then(|length| u16::try_from(length).ok())
            .ok_or_else(|| anyhow!("artifact name exceeds UNICODE_STRING bounds"))?;
        let unicode_name = UNICODE_STRING {
            Length: byte_len,
            MaximumLength: byte_len,
            Buffer: PWSTR(utf16.as_mut_ptr()),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: HANDLE(root.as_raw_handle()),
            ObjectName: &unicode_name,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: std::ptr::null(),
            SecurityQualityOfService: std::ptr::null(),
        };
        let mut handle = HANDLE::default();
        let mut io_status = IO_STATUS_BLOCK::default();
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                if disposition == FILE_CREATE {
                    FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE | SYNCHRONIZE
                } else {
                    FILE_GENERIC_READ | SYNCHRONIZE
                },
                &attributes,
                &mut io_status,
                None,
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_READ,
                disposition,
                FILE_NON_DIRECTORY_FILE
                    | FILE_OPEN_REPARSE_POINT
                    | FILE_SYNCHRONOUS_IO_NONALERT
                    | FILE_WRITE_THROUGH,
                None,
                0,
            )
        };
        if status != STATUS_SUCCESS {
            bail!(
                "create-new artifact failed closed with NTSTATUS {:#x}",
                status.0 as u32
            );
        }
        Ok(unsafe { File::from_raw_handle(handle.0) })
    }

    let stored = resolve(directory)?;
    if stored.object_kind != ObjectKind::Directory {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "artifact creation requires one selected directory reference",
            false,
        ));
    }
    if content_bytes.len() > max_bytes {
        return Err(error(
            AgentErrorKind::OutputLimitExceeded,
            "artifact content exceeds the requested binary artifact ceiling",
            false,
        ));
    }
    let (selected, _ancestor_handles, _) = super::windows_path_anchor::open_anchored(
        &stored.path,
        desk_file_recovery::windows::FileKind::Directory,
    )?;
    if selected.identity != stored.identity || !selected.metadata.is_dir() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected directory changed after reference issuance",
            false,
        ));
    }
    let result = (|| -> anyhow::Result<CreatedTextArtifact> {
        validate_name(file_name, max_name_bytes)?;
        let parent_identity = identity(&selected.handle)?;
        let mut created = relative_file(
            &selected.handle,
            &format!(".lad-artifact-{}", uuid::Uuid::new_v4()),
            FILE_CREATE,
        )?;
        let stage = (|| -> anyhow::Result<Identity> {
            created.write_all(content_bytes)?;
            created.sync_all()?;
            let staged = identity(&created)?;
            let encoded: Vec<_> = file_name.encode_utf16().collect();
            let size = size_of::<FILE_RENAME_INFORMATION>() + encoded.len() * 2;
            let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
            let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
            let mut status = IO_STATUS_BLOCK::default();
            claim().map_err(|e| anyhow!(e.message))?;
            let result = unsafe {
                (*info).Anonymous.ReplaceIfExists = false;
                (*info).RootDirectory = HANDLE(selected.handle.as_raw_handle());
                (*info).FileNameLength = (encoded.len() * 2) as u32;
                std::ptr::copy_nonoverlapping(
                    encoded.as_ptr(),
                    std::ptr::addr_of_mut!((*info).FileName).cast(),
                    encoded.len(),
                );
                NtSetInformationFile(
                    HANDLE(created.as_raw_handle()),
                    &mut status,
                    info.cast(),
                    size as u32,
                    FileRenameInformation,
                )
            };
            if result.0 < 0 {
                *created_effect = result.0 as u32 != 0xc0000035;
                bail!("create-new rename NTSTATUS {:#x}", result.0);
            }
            *created_effect = true;
            Ok(staged)
        })();
        if stage.is_err() && !*created_effect {
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
            unsafe {
                SetFileInformationByHandle(
                    HANDLE(created.as_raw_handle()),
                    FileDispositionInfo,
                    (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            }?;
        }
        let created_identity = stage?;
        drop(created);
        #[cfg(test)]
        run_artifact_after_close_hook();
        if identity(&selected.handle)? != parent_identity {
            bail!("target parent identity changed during artifact creation");
        }
        let mut verified = relative_file(&selected.handle, file_name, FILE_OPEN)?;
        if identity(&verified)? != created_identity {
            bail!("artifact identity changed before read-back verification");
        }
        let mut bytes = Vec::new();
        verified.seek(SeekFrom::Start(0))?;
        Read::by_ref(&mut verified)
            .take(content_bytes.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes != content_bytes {
            bail!("artifact read-back differs from requested bytes");
        }
        #[cfg(test)]
        run_before_issue_hook();
        let path = stored.path.join(file_name);
        let opened = open_verified(&path).map_err(|error| anyhow!(error.message))?;
        if identity(&opened.handle)? != created_identity || !opened.metadata.is_file() {
            bail!("artifact identity changed before durable reference issuance");
        }
        let file = issue_opened_with_lifetime(&path, opened, DURABLE_ARTIFACT_REF_TTL_SECS, true)
            .map_err(|error| anyhow!(error.message))?;
        drop(verified);
        Ok(CreatedTextArtifact {
            file,
            file_name: file_name.to_string(),
            byte_len: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(&bytes)),
        })
    })();
    result.map_err(|cause| {
        error(
            AgentErrorKind::InvalidInput,
            format!("create verified artifact: {cause}"),
            false,
        )
    })
}

#[cfg(test)]
type BeforeIssueHook = Box<dyn FnOnce() + Send>;
#[cfg(test)]
fn before_issue_hook() -> &'static Mutex<Option<BeforeIssueHook>> {
    static HOOK: OnceLock<Mutex<Option<BeforeIssueHook>>> = OnceLock::new();
    HOOK.get_or_init(|| Mutex::new(None))
}
#[cfg(test)]
fn run_before_issue_hook() {
    let hook = before_issue_hook().lock().unwrap().take();
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docx_publication_preserves_post_create_unknown_and_rejects_unsafe_names() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let directory = issue(temp.path()).unwrap();
        for name in [
            "../escape.docx",
            "copy.pptx",
            "NUL.docx",
            "copy.docx:stream",
        ] {
            assert!(matches!(
                publish_docx(&directory, name, b"content", || Ok(())),
                Err(PublishFailure::NotCreated(_))
            ));
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        let target = temp.path().join("interrupted.docx");
        set_artifact_after_close_hook(Box::new(move || {
            std::fs::write(&target, b"changed before readback").unwrap();
        }));
        assert!(matches!(
            publish_docx(&directory, "interrupted.docx", b"content", || Ok(())),
            Err(PublishFailure::OutcomeUnknown(_))
        ));
        assert_eq!(
            std::fs::read(temp.path().join("interrupted.docx")).unwrap(),
            b"changed before readback"
        );
        assert!(matches!(
            publish_docx(&directory, "interrupted.docx", b"content", || Ok(())),
            Err(PublishFailure::NotCreated(_))
        ));
    }

    #[test]
    fn verified_artifact_stays_pinned_until_reference_is_persisted() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let ancestor = temp.path().join("ancestor");
        let parent = ancestor.join("output");
        std::fs::create_dir_all(&parent).unwrap();
        let directory = issue(&parent).unwrap();
        let target = parent.join("pinned.pptx");
        let displaced = parent.join("displaced.pptx");
        let moved_parent = ancestor.join("moved-output");
        let moved_ancestor = temp.path().join("moved-ancestor");
        *before_issue_hook().lock().unwrap() = Some(Box::new(move || {
            assert!(std::fs::rename(&target, &displaced).is_err());
            assert!(std::fs::write(&target, b"replacement").is_err());
            assert!(std::fs::rename(&parent, &moved_parent).is_err());
            assert!(std::fs::rename(&ancestor, &moved_ancestor).is_err());
        }));
        let artifact =
            publish_pptx(&directory, "pinned.pptx", b"verified bytes", || Ok(())).unwrap();
        let reopened = read_verified_bytes(&artifact.file, artifact.byte_len).unwrap();
        assert_eq!(reopened.bytes, b"verified bytes");
        assert_eq!(reopened.sha256, artifact.sha256);
    }

    #[test]
    fn pptx_publication_distinguishes_collision_from_post_create_failure() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let directory = issue(temp.path()).unwrap();
        let bytes = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/office/title-notes.pptx"
        ));
        let result = publish_pptx(&directory, "copy.pptx", bytes, || Ok(())).unwrap();
        assert_eq!(result.byte_len, bytes.len() as u64);
        assert_eq!(std::fs::read(temp.path().join("copy.pptx")).unwrap(), bytes);
        assert!(matches!(
            publish_pptx(&directory, "copy.pptx", bytes, || Ok(())),
            Err(PublishFailure::NotCreated(_))
        ));
        assert!(matches!(
            publish_pptx(&directory, "../escape.pptx", bytes, || Ok(())),
            Err(PublishFailure::NotCreated(_))
        ));
        let target = temp.path().join("interrupted.pptx");
        set_artifact_after_close_hook(Box::new(move || {
            std::fs::write(&target, b"changed before readback").unwrap();
        }));
        assert!(matches!(
            publish_pptx(&directory, "interrupted.pptx", bytes, || Ok(())),
            Err(PublishFailure::OutcomeUnknown(_))
        ));
        assert_eq!(
            std::fs::read(temp.path().join("interrupted.pptx")).unwrap(),
            b"changed before readback"
        );
    }

    #[test]
    fn pptx_names_match_approved_utf8_bounds_without_expanding_legacy_names() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let directory = issue(temp.path()).unwrap();
        let bytes = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/office/title-notes.pptx"
        ));
        for name in [
            format!("{}.pptx", "a".repeat(250)),
            format!("{}x.pptx", "报告 ".repeat(35)),
        ] {
            assert!(name.len() > 200 && name.len() <= 255);
            assert!(desk_agent_protocol::computer_use::office_batch::valid_pptx_leaf(&name));
            assert!(create_binary_artifact(&directory, &name, bytes).is_err());
            assert!(!temp.path().join(&name).exists());
            let artifact = publish_pptx(&directory, &name, bytes, || Ok(())).unwrap();
            assert_eq!(artifact.file_name, name);
            assert_eq!(
                read_verified_bytes(&artifact.file, artifact.byte_len)
                    .unwrap()
                    .bytes,
                bytes
            );
            assert!(matches!(
                publish_pptx(&directory, &name, bytes, || Ok(())),
                Err(PublishFailure::NotCreated(_))
            ));
        }
        for name in [
            format!("{}.pptx", "a".repeat(251)),
            format!("{}.pptx", "中".repeat(84)),
        ] {
            assert!(name.len() > 255);
            assert!(!desk_agent_protocol::computer_use::office_batch::valid_pptx_leaf(&name));
            assert!(matches!(
                publish_pptx(&directory, &name, bytes, || Ok(())),
                Err(PublishFailure::NotCreated(_))
            ));
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[test]
    fn pptx_limit_does_not_expand_legacy_artifact_limit() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let directory = issue(temp.path()).unwrap();
        let bytes = vec![0; 4 * 1024 * 1024 + 1];
        assert!(create_binary_artifact(&directory, "legacy.bin", &bytes).is_err());
        assert!(!temp.path().join("legacy.bin").exists());
        assert_eq!(
            publish_pptx(&directory, "large.pptx", &bytes, || Ok(()))
                .unwrap()
                .byte_len,
            bytes.len() as u64
        );
        assert!(matches!(
            publish_pptx(
                &directory,
                "oversized.pptx",
                &vec![0; 16 * 1024 * 1024 + 1],
                || Ok(())
            ),
            Err(PublishFailure::NotCreated(_))
        ));
        assert!(!temp.path().join("oversized.pptx").exists());
    }
}
