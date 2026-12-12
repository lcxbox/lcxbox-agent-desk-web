//! Deterministic `.zip` / `.skill` package export stripping all internal host metadata.

use super::{MAX_ZIP_BYTES, PackageError, SkillPackage};
use crate::skill_store::assets::StoredSkillAssetBlob;
use std::collections::BTreeMap;
use std::io::{Cursor, Write};
use zip::CompressionMethod;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

/// Serializes `package` and its binary assets into a deterministic ZIP archive
/// rooted at `<name>/SKILL.md`, suitable for lossless re-import.
pub fn export_zip(
    package: &SkillPackage,
    assets: &[StoredSkillAssetBlob],
) -> Result<Vec<u8>, PackageError> {
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1))
        .last_modified_time(
            zip::DateTime::from_date_and_time(2025, 1, 1, 0, 0, 0)
                .expect("valid fixed zip timestamp"),
        )
        .unix_permissions(0o644);
    let mut entries: BTreeMap<&str, &[u8]> = BTreeMap::new();
    for resource in &package.resources {
        entries.insert(resource.path.as_str(), resource.text.as_bytes());
    }
    for asset in &package.assets {
        if !asset.bytes.is_empty() {
            entries.insert(asset.path.as_str(), asset.bytes.as_slice());
        }
    }
    for asset in assets {
        entries.insert(asset.meta.path.as_str(), asset.bytes.as_slice());
    }

    let skill_md = package.render_skill_md();
    entries.insert("SKILL.md", skill_md.as_bytes());
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (path, bytes) in entries {
        writer
            .start_file(format!("{}/{path}", package.name), options)
            .map_err(|_| PackageError::InvalidZip)?;
        // Force regular deflate boundaries so that even a solid-color image
        // stays below the importer's 200:1 expansion limit.
        for chunk in bytes.chunks(1024) {
            writer
                .write_all(chunk)
                .map_err(|_| PackageError::InvalidZip)?;
            writer.flush().map_err(|_| PackageError::InvalidZip)?;
        }
    }
    let bytes = writer
        .finish()
        .map_err(|_| PackageError::InvalidZip)?
        .into_inner();
    if bytes.len() > MAX_ZIP_BYTES {
        return Err(PackageError::ZipTooLarge);
    }
    Ok(bytes)
}
