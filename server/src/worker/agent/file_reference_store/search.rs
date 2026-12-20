//! Bounded directory subtree browsing (`inspect_files` recursive/relative)
//! and full-text directory search (`search_text_files`).
use super::*;
use desk_agent_protocol::computer_use::{
    FileContentSearchOutput, FileContentSearchParams, FileSearchFileMatches, FileSearchHit,
    MAX_FILE_SEARCH_DEPTH, MAX_FILE_SEARCH_MATCHES, MAX_FILE_SEARCH_OUTPUT_BYTES,
    MAX_FILE_SEARCH_QUERY_BYTES, validate_relative_path,
};
use std::collections::VecDeque;
use std::io::Write;
use std::time::{Duration, Instant};

#[derive(Default)]
struct CountingWriter(usize);

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Measure exact `OperationOutput::ReadContext(ReadContextOutput::FileMetadataInspect)`
/// UTF-8 byte length without cloning entries, using `"file-selection-" + 36-char UUID`
/// and `truncated: false` (1 byte conservative upper bound over `true`).
pub(super) fn encoded_inspect_len(
    entries: &[FileMetadataProjection],
    directory_entries: &[DirectoryEntryProjection],
) -> Result<usize, AgentError> {
    #[derive(serde::Serialize)]
    struct InspectWire<'a> {
        snapshot_id: &'a str,
        entries: &'a [FileMetadataProjection],
        directory_entries: &'a [DirectoryEntryProjection],
        truncated: bool,
        pagination_id: Option<&'a str>,
        pagination_consistency: Option<&'a str>,
        next_cursor: Option<&'a str>,
    }
    #[derive(serde::Serialize)]
    struct ReadContextWire<'a> {
        #[serde(rename = "FileMetadataInspect")]
        inner: InspectWire<'a>,
    }
    #[derive(serde::Serialize)]
    struct OutputWire<'a> {
        #[serde(rename = "ReadContext")]
        read_context: ReadContextWire<'a>,
    }
    let payload = OutputWire {
        read_context: ReadContextWire {
            inner: InspectWire {
                snapshot_id: "file-selection-00000000-0000-0000-0000-000000000000",
                entries,
                directory_entries,
                truncated: false,
                pagination_id: None,
                pagination_consistency: None,
                next_cursor: None,
            },
        },
    };
    let mut counter = CountingWriter::default();
    serde_json::to_writer(&mut counter, &payload).map_err(|_| {
        error(
            AgentErrorKind::Internal,
            "cannot encode selected file metadata",
            false,
        )
    })?;
    Ok(counter.0)
}

fn encoded_search_len(
    directory_snapshot_id: &str,
    files: &[FileSearchFileMatches],
) -> Result<usize, AgentError> {
    #[derive(serde::Serialize)]
    struct SearchWire<'a> {
        directory_snapshot_id: &'a str,
        files: &'a [FileSearchFileMatches],
        files_scanned: u32,
        files_matched: u32,
        skipped_credential_files: u32,
        skipped_binary_or_large_files: u32,
        truncated: bool,
        truncation_reason: &'a str,
    }
    #[derive(serde::Serialize)]
    struct ReadContextWire<'a> {
        #[serde(rename = "FileContentSearch")]
        inner: SearchWire<'a>,
    }
    #[derive(serde::Serialize)]
    struct OutputWire<'a> {
        #[serde(rename = "ReadContext")]
        read_context: ReadContextWire<'a>,
    }
    let payload = OutputWire {
        read_context: ReadContextWire {
            inner: SearchWire {
                directory_snapshot_id,
                files,
                // Reserve worst-case decimal width for every counter so later increments cannot overflow max_bytes.
                files_scanned: u32::MAX,
                files_matched: u32::MAX,
                skipped_credential_files: u32::MAX,
                skipped_binary_or_large_files: u32::MAX,
                truncated: true,
                // Upper bound across possible reasons ("max_scan_bytes" is longest).
                truncation_reason: "max_scan_bytes",
            },
        },
    };
    let mut counter = CountingWriter::default();
    serde_json::to_writer(&mut counter, &payload).map_err(|_| {
        error(
            AgentErrorKind::Internal,
            "cannot encode directory search output",
            false,
        )
    })?;
    Ok(counter.0)
}

fn exact_encoded_search_len(output: &FileContentSearchOutput) -> Result<usize, AgentError> {
    #[derive(serde::Serialize)]
    struct ReadContextWire<'a> {
        #[serde(rename = "FileContentSearch")]
        inner: &'a FileContentSearchOutput,
    }
    #[derive(serde::Serialize)]
    struct OutputWire<'a> {
        #[serde(rename = "ReadContext")]
        read_context: ReadContextWire<'a>,
    }
    let payload = OutputWire {
        read_context: ReadContextWire { inner: output },
    };
    let mut counter = CountingWriter::default();
    serde_json::to_writer(&mut counter, &payload).map_err(|_| {
        error(
            AgentErrorKind::Internal,
            "cannot encode directory search output",
            false,
        )
    })?;
    Ok(counter.0)
}

fn check_relative_non_staging(segments: &[&str]) -> Result<(), AgentError> {
    if segments.iter().any(|segment| is_artifact_stage(segment)) {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "private publication staging file",
            false,
        ));
    }
    Ok(())
}

struct SearchScanState {
    files: Vec<FileSearchFileMatches>,
    total_matches: usize,
    files_scanned: u32,
    files_matched: u32,
    total_bytes_scanned: u64,
    skipped_credential_files: u32,
    skipped_binary_or_large_files: u32,
    truncated: bool,
    truncation_reason: Option<String>,
}

fn scan_single_file(
    snapshot_id: &str,
    rel_path: &str,
    mut opened_file: OpenedFile,
    matcher: &SearchMatcher,
    params: &FileContentSearchParams,
    state: &mut SearchScanState,
) {
    if opened_file.metadata.len() > MAX_SEARCH_FILE_BYTES {
        state.skipped_binary_or_large_files = state.skipped_binary_or_large_files.saturating_add(1);
        return;
    }
    let mut bytes = Vec::with_capacity(opened_file.metadata.len() as usize);
    if Read::by_ref(&mut opened_file.handle)
        .take(MAX_SEARCH_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return;
    }
    if bytes.len() as u64 > MAX_SEARCH_FILE_BYTES || bytes.contains(&0) {
        state.skipped_binary_or_large_files = state.skipped_binary_or_large_files.saturating_add(1);
        return;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        state.skipped_binary_or_large_files = state.skipped_binary_or_large_files.saturating_add(1);
        return;
    };
    state.total_bytes_scanned = state.total_bytes_scanned.saturating_add(text.len() as u64);
    state.files_scanned = state.files_scanned.saturating_add(1);
    if crate::credential_paths::contains_private_key_block(&text) {
        state.skipped_credential_files = state.skipped_credential_files.saturating_add(1);
        return;
    }

    let lines: Vec<&str> = text.lines().collect();
    let mut file_matched = false;
    for (index, line_text) in lines.iter().enumerate() {
        if !matcher.matches_line(line_text) {
            continue;
        }
        if state.total_matches >= params.max_matches as usize {
            state.truncated = true;
            state.truncation_reason = Some("max_matches".into());
            break;
        }
        let hit = search_hit(
            &lines,
            index,
            params.context_lines as usize,
            params.max_bytes as usize,
        );
        if !file_matched {
            state.files.push(FileSearchFileMatches {
                relative_path: rel_path.to_owned(),
                matches: vec![hit],
            });
        } else if let Some(last) = state.files.last_mut() {
            last.matches.push(hit);
        }
        state.total_matches += 1;
        let mut fits = false;
        for attempt in 0..=2 {
            if encoded_search_len(snapshot_id, &state.files)
                .is_ok_and(|len| len <= params.max_bytes as usize)
            {
                fits = true;
                break;
            }
            let hit = state.files.last_mut().unwrap().matches.last_mut().unwrap();
            if hit.text.is_empty() {
                break;
            }
            if attempt == 0 && hit.text.contains('\n') {
                hit.start_line = hit.line;
                hit.text = (*line_text).to_owned();
            } else {
                hit.start_line = hit.line;
                hit.text.clear();
            }
        }
        if !fits {
            if let Some(last) = state.files.last_mut() {
                last.matches.pop();
                if last.matches.is_empty() {
                    state.files.pop();
                }
            }
            state.total_matches = state.total_matches.saturating_sub(1);
            state.truncated = true;
            state.truncation_reason = Some("max_bytes".into());
            break;
        }
        file_matched = true;
    }
    state.files_matched = state.files.len() as u32;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::subtree_unix as subtree;
#[cfg(windows)]
use super::subtree_windows as subtree;

const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
    ".idea",
    ".vscode",
    ".gradle",
    "Pods",
    "DerivedData",
];

const MAX_BROWSE_SCAN_ENTRIES: usize = 10_000;
const MAX_SEARCH_FILES: u32 = 2_000;
pub(super) const MAX_SEARCH_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SEARCH_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SEARCH_DURATION: Duration = Duration::from_secs(5);
const MAX_MATCH_SNIPPET_BYTES: usize = 512;

fn is_ignored_dir(name: &str, include_ignored: bool) -> bool {
    !include_ignored && DEFAULT_IGNORED_DIRS.contains(&name)
}

fn join_rel(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

fn full_candidate_path(root: &Path, rel: &str) -> PathBuf {
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        let mut path = root.to_path_buf();
        for segment in rel.split('/') {
            path.push(segment);
        }
        path
    }
}

pub(super) fn check_relative_dir_credentials(
    root_path: &Path,
    rel: &str,
) -> Result<(), AgentError> {
    let mut cur = root_path.to_path_buf();
    for segment in rel.split('/') {
        cur.push(segment);
        if let Some(kind) = crate::credential_paths::credential_kind(&cur) {
            return Err(credential_refusal(kind));
        }
    }
    Ok(())
}

pub(super) fn inspect_subtree(
    root_ref: &ObjectRef,
    stored: &StoredFile,
    opened: &OpenedFile,
    params: &FileMetadataInspectParams,
    filter: &ValidatedDirectoryFilter,
) -> Result<FileMetadataInspectOutput, AgentError> {
    let effective_depth = params.max_depth.unwrap_or(1);
    if !(1..=desk_agent_protocol::computer_use::MAX_INSPECT_FILES_DEPTH).contains(&effective_depth)
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "inspect_files max_depth exceeds the allowed tree depth",
            false,
        ));
    }
    if params.paginate || params.cursor.is_some() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "recursive or subdirectory inspect_files cannot combine with pagination",
            false,
        ));
    }

    let (start_handle, start_rel) = if let Some(rel) = params.relative_path.as_deref() {
        let segments = validate_relative_path(rel)
            .map_err(|msg| error(AgentErrorKind::InvalidInput, msg, false))?;
        check_relative_dir_credentials(&stored.path, rel)?;
        let handle = subtree::open_subdirectory_handle(stored, &opened.handle, &segments)?;
        (handle, rel.to_owned())
    } else {
        let handle = opened
            .handle
            .try_clone()
            .map_err(|cause| io_error("duplicate selected directory handle", cause))?;
        (handle, String::new())
    };

    let root_projection = FileMetadataProjection {
        object_ref: root_ref.clone(),
        display_name: stored
            .path
            .file_name()
            .map(|name| name.to_string_lossy().chars().take(512).collect())
            .unwrap_or_else(|| stored.path.to_string_lossy().chars().take(512).collect()),
        is_directory: true,
        byte_len: None,
        modified_at: opened
            .metadata
            .modified()
            .ok()
            .and_then(|time| jiff::Timestamp::try_from(time).ok())
            .map(desk_utils::datetime::rfc3339),
    };
    let entries = vec![root_projection];
    let mut directory_entries = Vec::new();
    let mut truncated = false;
    let mut scanned = 0usize;
    let mut queue = VecDeque::new();
    queue.push_back((start_handle, start_rel, 1u8));

    while let Some((dir_handle, rel_prefix, depth)) = queue.pop_front() {
        if directory_entries.len() >= params.max_entries.saturating_sub(1) as usize
            || scanned >= MAX_BROWSE_SCAN_ENTRIES
        {
            truncated = true;
            break;
        }
        let mut children = subtree::list_subdirectory_entries(stored, &dir_handle)?;
        children.sort_by(|left, right| {
            left.name
                .to_ascii_lowercase()
                .cmp(&right.name.to_ascii_lowercase())
                .then_with(|| left.name.cmp(&right.name))
        });

        for child in children {
            if scanned >= MAX_BROWSE_SCAN_ENTRIES {
                truncated = true;
                break;
            }
            scanned += 1;
            let child_rel = join_rel(&rel_prefix, &child.name);
            if validate_relative_path(&child_rel).is_err() {
                continue;
            }
            let full_path = full_candidate_path(&stored.path, &child_rel);
            if crate::credential_paths::credential_kind(&full_path).is_some() {
                continue;
            }
            if child.is_directory && is_ignored_dir(&child.name, params.include_ignored_dirs) {
                continue;
            }
            let include_entry = filter
                .matcher
                .as_ref()
                .is_none_or(|m| m.matches(&child_rel))
                && if child.is_directory {
                    !filter.is_active()
                } else {
                    filter.matches_file(&child.name, child.byte_len, child.modified_at)
                };
            if include_entry {
                if directory_entries.len() >= params.max_entries.saturating_sub(1) as usize {
                    truncated = true;
                    break;
                }
                directory_entries.push(DirectoryEntryProjection {
                    display_name: child.name.chars().take(512).collect(),
                    exact_name: None,
                    relative_path: Some(child_rel.clone()),
                    is_directory: child.is_directory,
                    byte_len: child.is_file.then_some(child.byte_len),
                    modified_at: child.modified_at.map(desk_utils::datetime::rfc3339),
                    object_ref: None,
                    parent_snapshot_id: stored.snapshot_id.clone(),
                });
                if encoded_inspect_len(&entries, &directory_entries)
                    .is_ok_and(|len| len > params.max_bytes as usize)
                {
                    directory_entries.pop();
                    truncated = true;
                    break;
                }
            }
            if child.is_directory
                && depth < effective_depth
                && let Some(sub_handle) =
                    subtree::open_child_directory_for_walk(stored, &dir_handle, &child.name)?
            {
                queue.push_back((sub_handle, child_rel, depth + 1));
            }
        }
        if truncated {
            break;
        }
    }

    Ok(FileMetadataInspectOutput {
        snapshot_id: format!("file-selection-{}", uuid::Uuid::new_v4()),
        entries,
        directory_entries,
        truncated,
        pagination_id: None,
        pagination_consistency: None,
        next_cursor: None,
    })
}

use desk_diagnose_core::search_matcher::SearchMatcher;

fn validate_extensions(raw: &[String]) -> Result<Vec<String>, AgentError> {
    if raw.len() > 16 {
        return Err(invalid_file_filter());
    }
    let mut normalized = Vec::with_capacity(raw.len());
    for ext in raw {
        let bytes = ext.as_bytes();
        if !(2..=17).contains(&bytes.len())
            || bytes[0] != b'.'
            || !bytes[1].is_ascii_alphanumeric()
            || !bytes[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(invalid_file_filter());
        }
        let lower = ext.to_ascii_lowercase();
        if !normalized.contains(&lower) {
            normalized.push(lower);
        }
    }
    Ok(normalized)
}

fn matches_extension(extensions: &[String], name: &str) -> bool {
    if extensions.is_empty() {
        return true;
    }
    extensions.iter().any(|ext| {
        name.get(name.len().saturating_sub(ext.len())..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(ext))
    })
}

fn search_hit(lines: &[&str], index: usize, context: usize, budget: usize) -> FileSearchHit {
    let line = index as u64 + 1;
    let mut bytes = lines[index].len();
    if bytes > budget {
        return FileSearchHit {
            line,
            start_line: line,
            text: String::new(),
        };
    }
    let (mut start, mut end) = (index, index);
    for step in 1..=context {
        if let Some(prev) = index.checked_sub(step)
            && start == prev + 1
            && bytes + 1 + lines[prev].len() <= MAX_MATCH_SNIPPET_BYTES
        {
            start = prev;
            bytes += 1 + lines[start].len();
        }
        if let Some(next) = lines.get(index + step)
            && end + 1 == index + step
            && bytes + 1 + next.len() <= MAX_MATCH_SNIPPET_BYTES
        {
            end += 1;
            bytes += 1 + next.len();
        }
    }
    FileSearchHit {
        line,
        start_line: start as u64 + 1,
        text: lines[start..=end].join("\n"),
    }
}

#[test]
fn file_evidence_selection_coordinates_and_oversize_hit() {
    let prefix = "x".repeat(512);
    let lines = [prefix.as_str(), "needle", "", "last"];
    let hit = search_hit(&lines, 1, 2, 4096);
    assert_eq!(
        (hit.start_line, hit.line, hit.text.as_str()),
        (2, 2, "needle\n\nlast")
    );
    assert_eq!(search_hit(&lines, 0, 2, 1024).text, prefix);
    assert!(search_hit(&lines, 0, 2, 128).text.is_empty());
}

pub(super) fn search_directory_text(
    params: &FileContentSearchParams,
) -> Result<FileContentSearchOutput, AgentError> {
    if params.directory.object_kind != ObjectKind::Directory {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "search_text_files requires a directory reference",
            false,
        ));
    }
    if params.query.is_empty() || params.query.len() > MAX_FILE_SEARCH_QUERY_BYTES {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "search query exceeds allowed length bounds",
            false,
        ));
    }
    if params.max_depth == 0
        || params.max_depth > MAX_FILE_SEARCH_DEPTH
        || params.max_matches == 0
        || params.max_matches > MAX_FILE_SEARCH_MATCHES
        || params.max_bytes < 512
        || params.max_bytes > MAX_FILE_SEARCH_OUTPUT_BYTES
        || params.context_lines > 5
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "search_text_files bounds exceed allowed limits",
            false,
        ));
    }
    let extensions = validate_extensions(&params.file_extensions)?;
    let matcher = SearchMatcher::build(&params.query, params.regex, params.case_sensitive)?;

    let stored = resolve(&params.directory)?;
    let opened = open_verified_for_read(&stored.path)?;
    if opened.identity != stored.identity || !opened.metadata.is_dir() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "selected directory changed after reference issuance",
            false,
        ));
    }

    let mut state = SearchScanState {
        files: Vec::new(),
        total_matches: 0,
        files_scanned: 0,
        files_matched: 0,
        total_bytes_scanned: 0,
        skipped_credential_files: 0,
        skipped_binary_or_large_files: 0,
        truncated: false,
        truncation_reason: None,
    };

    let mut queue = VecDeque::new();
    let started = Instant::now();
    if let Some(rel) = params.relative_path.as_deref() {
        let segments = validate_relative_path(rel)
            .map_err(|msg| error(AgentErrorKind::InvalidInput, msg, false))?;
        check_relative_non_staging(&segments)?;
        check_relative_dir_credentials(&stored.path, rel)?;
        match subtree::open_subtree_target(&stored, &opened.handle, &segments)? {
            subtree::SubtreeTarget::Directory(handle) => {
                queue.push_back((handle, rel.to_owned(), 1u8));
            }
            subtree::SubtreeTarget::File(opened_file) => {
                let leaf = segments.last().copied().unwrap_or(rel);
                if matches_extension(&extensions, leaf) {
                    scan_single_file(
                        &stored.snapshot_id,
                        rel,
                        opened_file,
                        &matcher,
                        params,
                        &mut state,
                    );
                }
            }
        }
    } else {
        let handle = opened
            .handle
            .try_clone()
            .map_err(|cause| io_error("duplicate selected directory handle", cause))?;
        queue.push_back((handle, String::new(), 1u8));
    }

    while let Some((dir_handle, rel_prefix, depth)) = queue.pop_front() {
        if started.elapsed() >= MAX_SEARCH_DURATION {
            state.truncated = true;
            state.truncation_reason = Some("time_limit".into());
            break;
        }
        let mut children = subtree::list_subdirectory_entries(&stored, &dir_handle)?;
        children.sort_by(|left, right| {
            left.name
                .to_ascii_lowercase()
                .cmp(&right.name.to_ascii_lowercase())
                .then_with(|| left.name.cmp(&right.name))
        });

        for child in children {
            if started.elapsed() >= MAX_SEARCH_DURATION {
                state.truncated = true;
                state.truncation_reason = Some("time_limit".into());
                break;
            }
            let child_rel = join_rel(&rel_prefix, &child.name);
            if validate_relative_path(&child_rel).is_err() {
                continue;
            }
            let full_path = full_candidate_path(&stored.path, &child_rel);
            if crate::credential_paths::credential_kind(&full_path).is_some() {
                if child.is_file {
                    state.skipped_credential_files =
                        state.skipped_credential_files.saturating_add(1);
                }
                continue;
            }
            if child.is_directory {
                if is_ignored_dir(&child.name, params.include_ignored_dirs) {
                    continue;
                }
                if depth < params.max_depth
                    && let Some(sub_handle) =
                        subtree::open_child_directory_for_walk(&stored, &dir_handle, &child.name)?
                {
                    queue.push_back((sub_handle, child_rel, depth + 1));
                }
                continue;
            }
            if !child.is_file || !matches_extension(&extensions, &child.name) {
                continue;
            }
            if child.byte_len > MAX_SEARCH_FILE_BYTES {
                state.skipped_binary_or_large_files =
                    state.skipped_binary_or_large_files.saturating_add(1);
                continue;
            }
            if !child.single_link {
                continue;
            }
            if state.files_scanned >= MAX_SEARCH_FILES {
                state.truncated = true;
                state.truncation_reason = Some("max_files".into());
                break;
            }
            if state.total_bytes_scanned >= MAX_SEARCH_TOTAL_BYTES {
                state.truncated = true;
                state.truncation_reason = Some("max_scan_bytes".into());
                break;
            }
            let Some(opened_file) =
                subtree::open_child_file_for_search(&stored, &dir_handle, &child.name)?
            else {
                continue;
            };
            scan_single_file(
                &stored.snapshot_id,
                &child_rel,
                opened_file,
                &matcher,
                params,
                &mut state,
            );
            if state.truncated {
                break;
            }
        }
        if state.truncated {
            break;
        }
    }

    let mut output = FileContentSearchOutput {
        directory_snapshot_id: stored.snapshot_id,
        files: state.files,
        files_scanned: state.files_scanned,
        files_matched: state.files_matched,
        skipped_credential_files: state.skipped_credential_files,
        skipped_binary_or_large_files: state.skipped_binary_or_large_files,
        truncated: state.truncated,
        truncation_reason: state.truncation_reason,
    };
    while exact_encoded_search_len(&output)? > params.max_bytes as usize {
        let Some(last) = output.files.last_mut() else {
            break;
        };
        last.matches.pop();
        if last.matches.is_empty() {
            output.files.pop();
        }
        output.files_matched = output.files.len() as u32;
        output.truncated = true;
        output.truncation_reason = Some("max_bytes".into());
    }
    Ok(output)
}
