//! Classify validated, absolute macOS paths without touching the filesystem.
use std::path::{Component, Path, PathBuf};

pub(crate) fn protected_root(path: &Path) -> Option<(PathBuf, &'static str)> {
    let mut parts = path.components();
    if parts.next()? != Component::RootDir {
        return None;
    }
    let mut name = || match parts.next()? {
        Component::Normal(part) => part.to_str(),
        _ => None,
    };
    let first = name()?;
    let (depth, category) = if first.eq_ignore_ascii_case("Volumes") {
        name()?;
        (2, "volume")
    } else if first.eq_ignore_ascii_case("Users") {
        name()?;
        let folder = name()?;
        if folder.eq_ignore_ascii_case("Desktop") {
            (3, "desktop")
        } else if folder.eq_ignore_ascii_case("Documents") {
            (3, "documents")
        } else if folder.eq_ignore_ascii_case("Downloads") {
            (3, "downloads")
        } else if folder.eq_ignore_ascii_case("Library") {
            let sub = name()?;
            if sub.eq_ignore_ascii_case("Mobile Documents") {
                (4, "icloud_drive")
            } else if sub.eq_ignore_ascii_case("CloudStorage") {
                name()?;
                (5, "cloud_storage")
            } else {
                return None;
            }
        } else {
            return None;
        }
    } else {
        return None;
    };
    Some((path.components().take(depth + 1).collect(), category))
}
