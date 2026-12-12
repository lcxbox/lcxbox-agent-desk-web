//! Bounded zip inspection and unpacking. Entries are read through explicit
//! byte limits and are never written to disk.

use super::{
    MAX_ASSET_BYTES, MAX_ASSETS, MAX_ASSETS_TOTAL_BYTES, MAX_BODY_BYTES, MAX_FRONTMATTER_BYTES,
    MAX_RESOURCE_BYTES, MAX_RESOURCES, MAX_UNPACKED_BYTES, MAX_ZIP_BYTES, PackageError, SKILL_FILE,
    frontmatter, has_executable_extension, is_executable_magic, known_unsupported_binary_extension,
    skip, static_asset_media_type, text_file, validate_name,
};
use desk_agent_protocol::ai_agent::skill::{
    SkillArchiveEntry, SkillArchiveInspection, SkillSkipReason, SkillSkippedFile,
};
use std::collections::BTreeSet;
use std::io::Read;

/// Hard upper bound on zip central directory entries before filtering.
pub const MAX_ARCHIVE_DIRECTORY_ENTRIES: usize = 16_384;
/// Bounded number of unpacked non-ignored entries within the selected skill member.
pub const MAX_ENTRIES: usize = 2048;
/// Maximum number of discovered skills reported by `inspect_archive`.
pub const MAX_ARCHIVE_SKILLS: usize = 64;
/// Larger expansion ratios are treated as a compression bomb.
const MAX_RATIO: u64 = 200;

pub(super) struct Unpacked {
    pub skill_md: String,
    pub files: Vec<(String, Vec<u8>)>,
    pub skipped: Vec<SkillSkippedFile>,
}

struct ZipFileRef {
    index: usize,
    name: String,
    size: u64,
    compressed_size: u64,
    is_symlink: bool,
}

pub(super) fn ignored(name: &str) -> bool {
    let trimmed = name.trim_start_matches('/');
    if trimmed.is_empty() {
        return true;
    }
    let mut parts = trimmed.split('/');
    let Some(base) = parts.next_back() else {
        return true;
    };
    if matches!(base, ".DS_Store" | "Thumbs.db" | "desktop.ini")
        || base.starts_with("._")
        || base.ends_with(".pyc")
        || base.ends_with(".pyo")
    {
        return true;
    }
    trimmed.split('/').any(|seg| {
        matches!(
            seg,
            "__MACOSX" | ".git" | "__pycache__" | "node_modules" | "venv" | ".venv"
        )
    })
}

type OpenedArchive<'a> = (zip::ZipArchive<std::io::Cursor<&'a [u8]>>, Vec<ZipFileRef>);

fn open_and_index(bytes: &[u8]) -> Result<OpenedArchive<'_>, PackageError> {
    if bytes.len() > MAX_ZIP_BYTES {
        return Err(PackageError::ZipTooLarge);
    }
    let mut archive =
        zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|_| PackageError::InvalidZip)?;
    if archive.len() > MAX_ARCHIVE_DIRECTORY_ENTRIES {
        return Err(PackageError::InvalidZip);
    }
    let mut entries = Vec::new();
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|_| PackageError::InvalidZip)?;
        let name = entry
            .name()
            .map_err(|_| PackageError::InvalidZip)?
            .into_owned();
        if entry.is_dir() || ignored(&name) {
            continue;
        }
        entries.push(ZipFileRef {
            index,
            name,
            size: entry.size(),
            compressed_size: entry.compressed_size(),
            is_symlink: entry.is_symlink(),
        });
    }
    Ok((archive, entries))
}

fn check_compression(entry: &ZipFileRef) -> Result<(), PackageError> {
    if entry.compressed_size == 0 && entry.size > 4096 {
        return Err(PackageError::InvalidZip);
    }
    if entry.compressed_size > 0 && entry.size / entry.compressed_size > MAX_RATIO {
        return Err(PackageError::InvalidZip);
    }
    Ok(())
}

fn read_skill_md(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    entry_ref: &ZipFileRef,
) -> Result<String, PackageError> {
    check_compression(entry_ref)?;
    let limit = MAX_BODY_BYTES + MAX_FRONTMATTER_BYTES + 1024;
    if entry_ref.size > limit as u64 {
        return Err(PackageError::BodyTooLarge);
    }
    let entry = archive
        .by_index(entry_ref.index)
        .map_err(|_| PackageError::InvalidZip)?;
    let mut data = Vec::new();
    entry
        .take(limit as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| PackageError::InvalidZip)?;
    if data.len() > limit {
        return Err(PackageError::BodyTooLarge);
    }
    String::from_utf8(data).map_err(|_| PackageError::InvalidFrontmatter("SKILL.md must be UTF-8"))
}

fn skill_member_root(path: &str) -> Option<&str> {
    if path == SKILL_FILE {
        Some("")
    } else {
        path.strip_suffix("/SKILL.md")
    }
}

fn belongs_to_member<'a>(entry_path: &'a str, member_root: &str) -> Option<&'a str> {
    if member_root.is_empty() {
        Some(entry_path)
    } else {
        entry_path
            .strip_prefix(member_root)
            .and_then(|rest| rest.strip_prefix('/'))
    }
}

fn normalize_member_root(member: &str) -> Result<String, PackageError> {
    let trimmed = member.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if !super::valid_path(trimmed) {
        return Err(PackageError::InvalidField("archive_member"));
    }
    Ok(trimmed.to_owned())
}

fn layout_priority(member_root: &str) -> u8 {
    if member_root.is_empty() {
        0
    } else if !member_root.contains('/') {
        1
    } else if member_root.starts_with("skills/")
        || member_root.contains("/skills/")
        || member_root.starts_with(".claude/skills/")
        || member_root.starts_with(".agents/skills/")
        || member_root.starts_with(".codex/skills/")
        || member_root.starts_with(".cursor/skills/")
    {
        2
    } else {
        3
    }
}

fn has_nested_member(roots: &[&str]) -> bool {
    for (i, &ancestor) in roots.iter().enumerate() {
        for (j, &descendant) in roots.iter().enumerate() {
            if i == j {
                continue;
            }
            if ancestor.is_empty() || descendant.starts_with(&format!("{ancestor}/")) {
                return true;
            }
        }
    }
    false
}

/// Discover all valid skills inside a `.zip` / `.skill` archive without writing to disk.
pub(crate) fn inspect_archive(bytes: &[u8]) -> Result<SkillArchiveInspection, PackageError> {
    let (mut archive, entries) = open_and_index(bytes)?;
    let skill_refs: Vec<&ZipFileRef> = entries
        .iter()
        .filter(|e| !e.is_symlink && skill_member_root(&e.name).is_some())
        .collect();
    if skill_refs.is_empty() {
        return Err(PackageError::MissingSkillFile);
    }

    let mut discovered: Vec<(SkillArchiveEntry, String)> = Vec::new();
    let mut first_error: Option<PackageError> = None;

    for entry_ref in skill_refs {
        let Some(root) = skill_member_root(&entry_ref.name) else {
            continue;
        };
        let raw_md = match read_skill_md(&mut archive, entry_ref) {
            Ok(md) => md,
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
                continue;
            }
        };
        let (fields, body) = match frontmatter::parse(&raw_md) {
            Ok(parsed) => parsed,
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
                continue;
            }
        };
        if let Err(err) = validate_name(&fields.name) {
            if first_error.is_none() {
                first_error = Some(err);
            }
            continue;
        }
        if body.trim().is_empty() {
            if first_error.is_none() {
                first_error = Some(PackageError::BodyEmpty);
            }
            continue;
        }
        let mut file_count = 0u64;
        let mut size_bytes = 0u64;
        for item in &entries {
            if belongs_to_member(&item.name, root).is_some() {
                file_count += 1;
                size_bytes = size_bytes.saturating_add(item.size);
            }
        }
        discovered.push((
            SkillArchiveEntry {
                member_root: root.to_owned(),
                name: fields.name,
                description: fields.description,
                file_count,
                size_bytes,
            },
            root.to_owned(),
        ));
        if discovered.len() >= MAX_ARCHIVE_SKILLS {
            break;
        }
    }

    if discovered.is_empty() {
        return Err(first_error.unwrap_or(PackageError::MissingSkillFile));
    }

    let root_strs: Vec<&str> = discovered.iter().map(|(_, r)| r.as_str()).collect();
    if has_nested_member(&root_strs) {
        return Err(PackageError::NestedSkillFile);
    }

    discovered.sort_by(|(a, _), (b, _)| {
        layout_priority(&a.member_root)
            .cmp(&layout_priority(&b.member_root))
            .then_with(|| a.member_root.cmp(&b.member_root))
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(SkillArchiveInspection {
        entries: discovered.into_iter().map(|(e, _)| e).collect(),
    })
}

pub(super) fn unpack(bytes: &[u8], archive_member: Option<&str>) -> Result<Unpacked, PackageError> {
    let member_root = match archive_member {
        Some(member) => {
            let root = normalize_member_root(member)?;
            // Still ensure archive itself passes structural inspection rules cleanly if needed,
            // or validate directly during unpacking below.
            root
        }
        None => {
            let inspection = inspect_archive(bytes)?;
            if inspection.entries.len() > 1 {
                return Err(PackageError::MultipleSkillsInArchive);
            }
            inspection
                .entries
                .into_iter()
                .next()
                .ok_or(PackageError::MissingSkillFile)?
                .member_root
        }
    };

    let (mut archive, entries) = open_and_index(bytes)?;
    let selected: Vec<ZipFileRef> = entries
        .into_iter()
        .filter(|e| belongs_to_member(&e.name, &member_root).is_some())
        .collect();
    if selected.len() > MAX_ENTRIES {
        return Err(PackageError::InvalidZip);
    }
    // Check that no nested `SKILL.md` exists inside the selected member.
    let mut skill_md_count = 0usize;
    for item in &selected {
        let rel = belongs_to_member(&item.name, &member_root).unwrap_or(&item.name);
        if rel == SKILL_FILE {
            skill_md_count += 1;
        } else if rel.ends_with("/SKILL.md") && !item.is_symlink {
            return Err(PackageError::NestedSkillFile);
        }
    }
    if skill_md_count == 0 {
        return Err(PackageError::MissingSkillFile);
    }

    let mut unpacked = Unpacked {
        skill_md: String::new(),
        files: Vec::new(),
        skipped: Vec::new(),
    };
    let mut seen_paths = BTreeSet::new();
    let mut accepted_resources = 0usize;
    let mut accepted_assets = 0usize;
    let mut total = 0usize;
    let mut assets_total = 0usize;
    let mut skill_md = None;

    for item in selected {
        let rel = belongs_to_member(&item.name, &member_root)
            .unwrap_or(&item.name)
            .to_owned();
        if item.is_symlink {
            if rel == SKILL_FILE {
                return Err(PackageError::MissingSkillFile);
            }
            unpacked
                .skipped
                .push(skip(rel, SkillSkipReason::InvalidPath));
            continue;
        }
        if rel == SKILL_FILE {
            let md = read_skill_md(&mut archive, &item)?;
            total += md.len();
            if total > MAX_UNPACKED_BYTES {
                return Err(PackageError::UnpackedTooLarge);
            }
            skill_md = Some(md);
            continue;
        }
        if !super::valid_path(&rel) || !seen_paths.insert(rel.clone()) {
            unpacked
                .skipped
                .push(skip(rel, SkillSkipReason::InvalidPath));
            continue;
        }
        if has_executable_extension(&rel) {
            return Err(PackageError::ExecutableBinary(rel));
        }
        // Probe header magic before size-skipping so disguised executables never bypass rejection.
        let mut probe = Vec::new();
        {
            let entry = archive
                .by_index(item.index)
                .map_err(|_| PackageError::InvalidZip)?;
            entry
                .take(4096)
                .read_to_end(&mut probe)
                .map_err(|_| PackageError::InvalidZip)?;
        }
        if is_executable_magic(&probe) {
            return Err(PackageError::ExecutableBinary(rel));
        }
        if static_asset_media_type(&rel).is_some() {
            if item.size > MAX_ASSET_BYTES as u64 {
                unpacked.skipped.push(skip(rel, SkillSkipReason::TooLarge));
                continue;
            }
            check_compression(&item)?;
            let entry = archive
                .by_index(item.index)
                .map_err(|_| PackageError::InvalidZip)?;
            let mut data = Vec::new();
            entry
                .take(MAX_ASSET_BYTES as u64 + 1)
                .read_to_end(&mut data)
                .map_err(|_| PackageError::InvalidZip)?;
            if data.len() > MAX_ASSET_BYTES {
                unpacked.skipped.push(skip(rel, SkillSkipReason::TooLarge));
                continue;
            }
            if accepted_assets >= MAX_ASSETS {
                unpacked
                    .skipped
                    .push(skip(rel, SkillSkipReason::TooManyFiles));
                continue;
            }
            assets_total += data.len();
            if assets_total > MAX_ASSETS_TOTAL_BYTES {
                return Err(PackageError::UnpackedTooLarge);
            }
            accepted_assets += 1;
            unpacked.files.push((rel, data));
            continue;
        }
        if known_unsupported_binary_extension(&rel) {
            unpacked
                .skipped
                .push(skip(rel, SkillSkipReason::UnsupportedBinary));
            continue;
        }
        check_compression(&item)?;
        if rel == super::openai_manifest::OPENAI_MANIFEST_PATH
            && item.size > super::openai_manifest::MAX_OPENAI_MANIFEST_BYTES as u64
        {
            return Err(PackageError::InvalidField(
                super::openai_manifest::OPENAI_MANIFEST_PATH,
            ));
        }
        if item.size > MAX_RESOURCE_BYTES as u64 {
            let is_bin = probe.contains(&0)
                || matches!(std::str::from_utf8(&probe), Err(err) if err.error_len().is_some());
            unpacked.skipped.push(skip(
                rel,
                if is_bin {
                    SkillSkipReason::UnsupportedBinary
                } else {
                    SkillSkipReason::TooLarge
                },
            ));
            continue;
        }
        let entry = archive
            .by_index(item.index)
            .map_err(|_| PackageError::InvalidZip)?;
        let mut data = Vec::new();
        entry
            .take(MAX_RESOURCE_BYTES as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|_| PackageError::InvalidZip)?;
        if data.len() > MAX_RESOURCE_BYTES {
            let is_bin = text_file(data).is_none();
            unpacked.skipped.push(skip(
                rel,
                if is_bin {
                    SkillSkipReason::UnsupportedBinary
                } else {
                    SkillSkipReason::TooLarge
                },
            ));
            continue;
        }
        // Binary check happens BEFORE adding to `total` text quota.
        let Some(text) = text_file(data) else {
            unpacked
                .skipped
                .push(skip(rel, SkillSkipReason::UnsupportedBinary));
            continue;
        };
        if accepted_resources >= MAX_RESOURCES {
            unpacked
                .skipped
                .push(skip(rel, SkillSkipReason::TooManyFiles));
            continue;
        }
        total += text.len();
        if total > MAX_UNPACKED_BYTES {
            return Err(PackageError::UnpackedTooLarge);
        }
        accepted_resources += 1;
        unpacked.files.push((rel, text.into_bytes()));
    }
    unpacked.skill_md = skill_md.ok_or(PackageError::MissingSkillFile)?;
    Ok(unpacked)
}
