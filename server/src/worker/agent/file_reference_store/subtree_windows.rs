//! Handle-relative subtree traversal for Windows hosts (`NtCreateFile` + `FILE_OPEN_REPARSE_POINT` + `FileNameInfo`).
use super::*;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT, NTCREATEFILE_CREATE_OPTIONS, NtCreateFile,
};
use windows::Win32::Foundation::{
    HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, STATUS_SUCCESS, UNICODE_STRING,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ACCESS_RIGHTS, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_GENERIC_READ, FILE_ID_BOTH_DIR_INFO,
    FILE_NAME_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, FileNameInfo,
    GetFileInformationByHandle, GetFileInformationByHandleEx, SYNCHRONIZE,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;
use windows::core::PWSTR;

#[derive(Debug, Clone)]
pub(super) struct SubtreeEntry {
    pub(super) name: String,
    pub(super) is_directory: bool,
    pub(super) is_file: bool,
    pub(super) byte_len: u64,
    pub(super) modified_at: Option<jiff::Timestamp>,
    pub(super) single_link: bool,
}

fn verify_exact_segment_name(handle: &File, expected_segment: &str) -> Result<(), AgentError> {
    let mut buffer = vec![0u8; 4096];
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(handle.as_raw_handle()),
            FileNameInfo,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    }
    .map_err(|cause| {
        error(
            AgentErrorKind::InvalidInput,
            format!("read Windows file name info: {cause}"),
            false,
        )
    })?;
    let header_len = std::mem::offset_of!(FILE_NAME_INFO, FileName);
    if buffer.len() < header_len {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "Windows file name info buffer too small",
            false,
        ));
    }
    let byte_len = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
    if !byte_len.is_multiple_of(2) || header_len + byte_len > buffer.len() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "Windows file name info length is invalid",
            false,
        ));
    }
    let name_utf16 = buffer[header_len..header_len + byte_len]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect::<Vec<_>>();
    let full_name = String::from_utf16(&name_utf16).map_err(|_| {
        error(
            AgentErrorKind::InvalidInput,
            "Windows file name contains invalid UTF-16",
            false,
        )
    })?;
    let leaf = full_name.rsplit('\\').next().unwrap_or(&full_name);
    if !leaf.eq_ignore_ascii_case(expected_segment) {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "Windows 8.3 short-name or alias traversal is not permitted",
            false,
        ));
    }
    Ok(())
}

fn nt_open_relative(
    parent: &File,
    segment: &str,
    access: FILE_ACCESS_RIGHTS,
    share: FILE_SHARE_MODE,
    options: NTCREATEFILE_CREATE_OPTIONS,
) -> Result<(File, BY_HANDLE_FILE_INFORMATION), NTSTATUS> {
    if segment.is_empty()
        || segment.len() > 512
        || matches!(segment, "." | "..")
        || segment
            .chars()
            .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
        || segment.ends_with(['.', ' '])
    {
        return Err(NTSTATUS(-1073741773_i32)); // STATUS_OBJECT_NAME_INVALID
    }
    let mut utf16 = segment.encode_utf16().collect::<Vec<_>>();
    let Some(byte_len) = utf16
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .and_then(|len| u16::try_from(len).ok())
    else {
        return Err(NTSTATUS(-1073741773_i32));
    };
    let unicode_name = UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: PWSTR(utf16.as_mut_ptr()),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: HANDLE(parent.as_raw_handle()),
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
            access | SYNCHRONIZE,
            &attributes,
            &mut io_status,
            None,
            FILE_ATTRIBUTE_NORMAL,
            share,
            FILE_OPEN,
            options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            None,
            0,
        )
    };
    if status != STATUS_SUCCESS {
        return Err(status);
    }
    let file = unsafe { File::from_raw_handle(handle.0) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.is_err() {
        return Err(NTSTATUS(-1073741823_i32)); // STATUS_UNSUCCESSFUL
    }
    Ok((file, info))
}

pub(super) fn identity_from_info(info: &BY_HANDLE_FILE_INFORMATION) -> FileIdentity {
    let mut content_revision = [0; 32];
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        for (slot, value) in content_revision.as_chunks_mut::<4>().0.iter_mut().zip([
            info.nFileSizeHigh,
            info.nFileSizeLow,
            info.ftLastWriteTime.dwHighDateTime,
            info.ftLastWriteTime.dwLowDateTime,
            info.ftCreationTime.dwHighDateTime,
            info.ftCreationTime.dwLowDateTime,
        ]) {
            *slot = value.to_le_bytes();
        }
    }
    FileIdentity {
        primary: info.dwVolumeSerialNumber as u64,
        secondary: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        content_revision,
    }
}

pub(super) fn open_subdirectory_handle(
    stored: &StoredFile,
    root_handle: &File,
    segments: &[&str],
) -> Result<File, AgentError> {
    let mut current = root_handle
        .try_clone()
        .map_err(|cause| io_error("duplicate selected directory handle", cause))?;
    for segment in segments {
        let (next, info) = nt_open_relative(
            &current,
            segment,
            FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_DIRECTORY_FILE,
        )
        .map_err(|status| {
            error(
                AgentErrorKind::InvalidInput,
                format!(
                    "open subtree directory failed with NTSTATUS {:#x}",
                    status.0 as u32
                ),
                false,
            )
        })?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "reparse-point traversal is not permitted inside directory scope",
                false,
            ));
        }
        if info.dwVolumeSerialNumber as u64 != stored.identity.primary {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "cross-volume directory traversal is not permitted",
                false,
            ));
        }
        verify_exact_segment_name(&next, segment)?;
        current = next;
    }
    Ok(current)
}

pub(super) enum SubtreeTarget {
    Directory(File),
    File(OpenedFile),
}

pub(super) fn open_subtree_target(
    stored: &StoredFile,
    root_handle: &File,
    segments: &[&str],
) -> Result<SubtreeTarget, AgentError> {
    let (leaf, parent_segments) = segments.split_last().ok_or_else(|| {
        error(
            AgentErrorKind::InvalidInput,
            "relative_path must identify a file or directory inside the root",
            false,
        )
    })?;
    let parent = if parent_segments.is_empty() {
        root_handle
            .try_clone()
            .map_err(|cause| io_error("duplicate selected directory handle", cause))?
    } else {
        open_subdirectory_handle(stored, root_handle, parent_segments)?
    };
    let (handle, info) = nt_open_relative(
        &parent,
        leaf,
        FILE_GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_DELETE,
        NTCREATEFILE_CREATE_OPTIONS::default(),
    )
    .map_err(|status| {
        error(
            AgentErrorKind::InvalidInput,
            format!(
                "open subtree target failed with NTSTATUS {:#x}",
                status.0 as u32
            ),
            false,
        )
    })?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "reparse-point entries cannot be traversed or read inside directory scope",
            false,
        ));
    }
    if info.dwVolumeSerialNumber as u64 != stored.identity.primary {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "cross-volume subtree target is not permitted",
            false,
        ));
    }
    verify_exact_segment_name(&handle, leaf)?;
    let metadata = handle
        .metadata()
        .map_err(|cause| io_error("read subtree target metadata", cause))?;
    if metadata.is_dir() {
        return Ok(SubtreeTarget::Directory(handle));
    }
    if !metadata.is_file() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected relative_path is not a regular file or directory",
            false,
        ));
    }
    if info.nNumberOfLinks != 1 {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "hardlinked files cannot be read across directory scope",
            false,
        ));
    }
    Ok(SubtreeTarget::File(OpenedFile {
        handle,
        identity: identity_from_info(&info),
        metadata,
    }))
}

pub(super) fn open_subtree_file(
    stored: &StoredFile,
    root_handle: &File,
    segments: &[&str],
) -> Result<OpenedFile, AgentError> {
    let (leaf, parent_segments) = segments.split_last().ok_or_else(|| {
        error(
            AgentErrorKind::InvalidInput,
            "relative_path must identify a file inside the directory",
            false,
        )
    })?;
    let parent = if parent_segments.is_empty() {
        root_handle
            .try_clone()
            .map_err(|cause| io_error("duplicate selected directory handle", cause))?
    } else {
        open_subdirectory_handle(stored, root_handle, parent_segments)?
    };
    let (handle, info) = nt_open_relative(
        &parent,
        leaf,
        FILE_GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_DELETE,
        FILE_NON_DIRECTORY_FILE,
    )
    .map_err(|status| {
        error(
            AgentErrorKind::InvalidInput,
            format!(
                "open subtree file failed with NTSTATUS {:#x}",
                status.0 as u32
            ),
            false,
        )
    })?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "reparse-point files cannot be read inside directory scope",
            false,
        ));
    }
    if info.dwVolumeSerialNumber as u64 != stored.identity.primary {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "cross-volume file reads are not permitted",
            false,
        ));
    }
    if info.nNumberOfLinks != 1 {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "hardlinked files cannot be read across directory scope",
            false,
        ));
    }
    verify_exact_segment_name(&handle, leaf)?;
    let metadata = handle
        .metadata()
        .map_err(|cause| io_error("read subtree file metadata", cause))?;
    if !metadata.is_file() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected relative_path is not a regular file",
            false,
        ));
    }
    Ok(OpenedFile {
        handle,
        identity: identity_from_info(&info),
        metadata,
    })
}

pub(super) fn list_subdirectory_entries(
    _stored: &StoredFile,
    dir_handle: &File,
) -> Result<Vec<SubtreeEntry>, AgentError> {
    let mut entries = Vec::new();
    let mut restart = true;
    loop {
        let mut buffer = vec![0u8; 64 * 1024];
        let class = if restart {
            FileIdBothDirectoryRestartInfo
        } else {
            FileIdBothDirectoryInfo
        };
        restart = false;
        let result = unsafe {
            GetFileInformationByHandleEx(
                HANDLE(dir_handle.as_raw_handle()),
                class,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
            )
        };
        if let Err(cause) = result {
            if cause.code()
                == windows::core::HRESULT::from_win32(
                    windows::Win32::Foundation::ERROR_NO_MORE_FILES.0,
                )
            {
                return Ok(entries);
            }
            return Err(error(
                AgentErrorKind::InvalidInput,
                format!("enumerate subtree directory handle: {cause}"),
                false,
            ));
        }
        let mut offset = 0usize;
        loop {
            let header_len = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
            if offset + header_len > buffer.len() {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "directory enumeration returned a malformed record",
                    false,
                ));
            }
            let info = unsafe {
                std::ptr::read_unaligned(
                    buffer.as_ptr().add(offset).cast::<FILE_ID_BOTH_DIR_INFO>(),
                )
            };
            let name_len = info.FileNameLength as usize;
            let name_start = offset + header_len;
            if !name_len.is_multiple_of(2) || name_start + name_len > buffer.len() {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "directory enumeration returned an invalid file name",
                    false,
                ));
            }
            let name_utf16 = buffer[name_start..name_start + name_len]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_le_bytes(pair))
                .collect::<Vec<_>>();
            if let Ok(name) = String::from_utf16(&name_utf16) {
                let reparse = info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
                if name != "."
                    && name != ".."
                    && !is_artifact_stage(&name)
                    && !reparse
                    && !name.is_empty()
                    && !name
                        .chars()
                        .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
                    && !name.ends_with(['.', ' '])
                {
                    let is_directory = info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
                    let byte_len = if is_directory {
                        0
                    } else {
                        info.EndOfFile.max(0) as u64
                    };
                    let modified_at = windows_file_time_value(info.LastWriteTime);
                    entries.push(SubtreeEntry {
                        name,
                        is_directory,
                        is_file: !is_directory,
                        byte_len,
                        modified_at,
                        single_link: true,
                    });
                }
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            let next = info.NextEntryOffset as usize;
            if next < header_len || offset + next >= buffer.len() {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "directory enumeration returned an invalid record offset",
                    false,
                ));
            }
            offset += next;
        }
    }
}

pub(super) fn open_child_directory_for_walk(
    stored: &StoredFile,
    parent_handle: &File,
    segment: &str,
) -> Result<Option<File>, AgentError> {
    let Ok((child, info)) = nt_open_relative(
        parent_handle,
        segment,
        FILE_READ_ATTRIBUTES | FILE_GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        FILE_DIRECTORY_FILE,
    ) else {
        return Ok(None);
    };
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || info.dwVolumeSerialNumber as u64 != stored.identity.primary
        || verify_exact_segment_name(&child, segment).is_err()
    {
        return Ok(None);
    }
    Ok(Some(child))
}

pub(super) fn open_child_file_for_search(
    stored: &StoredFile,
    parent_handle: &File,
    segment: &str,
) -> Result<Option<OpenedFile>, AgentError> {
    let Ok((handle, info)) = nt_open_relative(
        parent_handle,
        segment,
        FILE_GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_DELETE,
        FILE_NON_DIRECTORY_FILE,
    ) else {
        return Ok(None);
    };
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || info.dwVolumeSerialNumber as u64 != stored.identity.primary
        || info.nNumberOfLinks != 1
        || verify_exact_segment_name(&handle, segment).is_err()
    {
        return Ok(None);
    }
    let Ok(metadata) = handle.metadata() else {
        return Ok(None);
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    Ok(Some(OpenedFile {
        handle,
        identity: identity_from_info(&info),
        metadata,
    }))
}
