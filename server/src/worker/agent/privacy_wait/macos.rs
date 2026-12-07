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
    let (depth, category) = match name()? {
        "Volumes" => {
            name()?;
            (2, "volume")
        }
        "Users" => {
            name()?;
            match name()? {
                "Desktop" => (3, "desktop"),
                "Documents" => (3, "documents"),
                "Downloads" => (3, "downloads"),
                "Library" => match name()? {
                    "Mobile Documents" => (4, "icloud_drive"),
                    "CloudStorage" => {
                        name()?;
                        (5, "cloud_storage")
                    }
                    _ => return None,
                },
                _ => return None,
            }
        }
        _ => return None,
    };
    Some((path.components().take(depth + 1).collect(), category))
}
