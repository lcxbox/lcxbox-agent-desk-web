use super::{
    HOST_NAME, NativeManifestStatus, NativeMessagingManifest, read_manifest_status,
    write_manifest_file,
};
use std::path::{Path, PathBuf};

const PRIMARY_BROWSER_REL: &str = "Google/Chrome";
const OPTIONAL_BROWSER_RELS: &[&str] =
    &["Chromium", "BraveSoftware/Brave-Browser", "Microsoft Edge"];

fn app_support_dir() -> std::io::Result<PathBuf> {
    let home = crate::user_home::current().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "could not resolve current user home directory",
        )
    })?;
    Ok(PathBuf::from(home).join("Library/Application Support"))
}

fn manifest_targets(base: &Path) -> Vec<(bool, PathBuf)> {
    let mut targets = Vec::with_capacity(1 + OPTIONAL_BROWSER_RELS.len());
    targets.push((
        true,
        base.join(PRIMARY_BROWSER_REL)
            .join("NativeMessagingHosts")
            .join(format!("{HOST_NAME}.json")),
    ));
    for rel in OPTIONAL_BROWSER_RELS {
        let browser_dir = base.join(rel);
        targets.push((
            browser_dir.is_dir(),
            browser_dir
                .join("NativeMessagingHosts")
                .join(format!("{HOST_NAME}.json")),
        ));
    }
    targets
}

pub(super) fn register_platform(
    manifest: &NativeMessagingManifest,
) -> std::io::Result<Vec<PathBuf>> {
    let base = app_support_dir()?;
    let mut written = Vec::new();
    for (should_write, path) in manifest_targets(&base) {
        if should_write || path.exists() {
            write_manifest_file(&path, manifest)?;
            written.push(path);
        }
    }
    Ok(written)
}

pub(super) fn status_platform(
    expected_executable: &Path,
) -> std::io::Result<Vec<NativeManifestStatus>> {
    let base = app_support_dir()?;
    let mut results = Vec::new();
    for (should_check, path) in manifest_targets(&base) {
        if should_check || path.exists() {
            results.push(read_manifest_status(
                &path,
                path.display().to_string(),
                expected_executable,
            ));
        }
    }
    Ok(results)
}

pub(super) fn uninstall_platform() -> std::io::Result<usize> {
    let base = app_support_dir()?;
    let mut removed = 0;
    for (_, path) in manifest_targets(&base) {
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}
