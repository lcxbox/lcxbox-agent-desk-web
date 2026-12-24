//! Exclusive child publication. An anchor cannot be redeemed as a read handle.
use super::*;
use desk_agent_protocol::computer_use::{
    ComputerActionOutput, ComputerActionResultClass as Class, ComputerActionStepFact,
};
use publication::Receipt;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

fn refused() -> AgentError {
    error(
        AgentErrorKind::PermissionDenied,
        "Use a new safe directory name under an existing, unprotected canonical parent. For an existing directory use request_directory.",
        false,
    )
}

fn allowed(path: &Path, name: &str, data: Option<PathBuf>) -> Result<(), AgentError> {
    let child = path.join(name);
    if !desk_diagnose_core::work_directory::valid_leaf(name)
        || child.ancestors().any(|p| {
            crate::credential_paths::credential_kind(p).is_some()
                || p.file_name().and_then(|s| s.to_str()).is_some_and(|s| {
                    matches!(
                        s.to_ascii_lowercase().as_str(),
                        ".ssh" | ".aws" | ".gnupg" | ".kube" | ".azure"
                    )
                })
        })
        || crate::worker::exec_snapshot::ProtectedRoots::current(data).refuses_write_root(&child)
    {
        return Err(refused());
    }
    Ok(())
}
pub(super) fn anchor(
    path: &Path,
    name: &str,
    checkpoint: &dyn Fn(DirectoryStep) -> Result<(), AgentError>,
) -> Result<DirectoryOutput, AgentError> {
    let parent = open_directory_candidate(path, checkpoint)?;
    let (canonical, canonical_path, parent) = prepare_directory(path, parent, None, checkpoint)?;
    if canonical.as_os_str() != path.as_os_str() {
        return Err(refused());
    }
    allowed(&canonical, name, None)?;
    #[cfg(unix)]
    unix::controlled(&parent)?;
    checkpoint(DirectoryStep::Issue)?;
    let directory = issue_reference(
        &canonical,
        parent,
        Retention::Worker,
        true,
        Some(name.to_owned()),
    )?;
    Ok(DirectoryOutput {
        canonical_path,
        directory,
        verified_files: Vec::new(),
    })
}

fn check(parent: &Path, expected: &FileIdentity) -> Result<(), AgentError> {
    if &open_directory_candidate(parent, &|_| Ok(()))?.identity != expected
        || std::fs::canonicalize(parent).ok().as_deref() != Some(parent)
    {
        return Err(refused());
    }
    Ok(())
}

pub(crate) fn create(
    target: &ObjectRef,
    parent: &str,
    name: &str,
    data: Option<PathBuf>,
    lease: impl Fn() -> Result<(), AgentError>,
) -> Receipt {
    let mut published = false;
    let result = (|| -> Result<DirectoryOutput, AgentError> {
        let stored = resolve_with_leaf(target, Some(name))?;
        if stored.path.as_os_str() != std::ffi::OsStr::new(parent) {
            return Err(refused());
        }
        allowed(&stored.path, name, data)?;
        check(&stored.path, &stored.identity)?;
        let pinned = stored.pin.as_ref().ok_or_else(refused)?;
        let before_publish = || {
            check(&stored.path, &stored.identity)?;
            lease()
        };
        lease()?;
        #[cfg(unix)]
        let selected = unix::publish(pinned, name, before_publish, &mut published)?;
        #[cfg(windows)]
        let selected = windows::publish(pinned, name, before_publish, &mut published)?;
        let path = stored.path.join(name);
        let (canonical, canonical_path, reopened) =
            prepare_directory(&path, selected, Some(&stored.path), &|_| Ok(()))?;
        if path != canonical
            || std::fs::read_dir(&path)
                .map_err(|_| refused())?
                .next()
                .is_some()
        {
            return Err(refused());
        }
        check(&stored.path, &stored.identity)?;
        lease()?;
        let directory = issue_reference(&canonical, reopened, Retention::Worker, true, None)?;
        Ok(DirectoryOutput {
            canonical_path,
            directory,
            verified_files: Vec::new(),
        })
    })();
    match result {
        Ok(created) => (
            Class::Verified,
            vec![ComputerActionStepFact {
                index: 0,
                changed: true,
                verified: true,
                summary: "Created an empty directory".into(),
            }],
            None,
            Some(ComputerActionOutput::WorkDirectory(created)),
        ),
        Err(_) if published => (
            Class::OutcomeUnknown, vec![],
            Some("Directory publication could not be verified. No access granted. Inspect before retrying.".into()),
            None,
        ),
        Err(e) => (Class::Failed, vec![], Some(e.message), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parent_is_single_use_and_publication_never_adopts_existing_objects() {
        let _guard = file_store_test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(tmp.path()).unwrap();
        let new_anchor = || anchor(&path, "reports", &|_| Ok(())).unwrap().directory;
        let parent = new_anchor();
        assert!(
            desk_utils::datetime::parse_rfc3339(&parent.expires_at).unwrap()
                > jiff::Timestamp::now()
        );
        let mut forged = parent.clone();
        forged.expires_at.clear();
        assert!(resolve_with_leaf(&forged, Some("reports")).is_err());
        assert!(resolve(&parent).is_err());
        let run =
            |target: &ObjectRef| create(target, path.to_str().unwrap(), "reports", None, || Ok(()));
        let (class, _, _, output) = run(&parent);
        assert_eq!(class, Class::Verified);
        let Some(ComputerActionOutput::WorkDirectory(created)) = output else {
            panic!()
        };
        assert!(created.directory.expires_at.is_empty());
        assert_eq!(
            resolve(&created.directory).unwrap().path,
            path.join("reports")
        );
        assert_eq!(run(&parent).0, Class::Failed);
        assert_eq!(run(&new_anchor()).0, Class::Failed);
        assert!(anchor(&path, "../escape", &|_| Ok(())).is_err());
        assert!(anchor(&path, ".ssh", &|_| Ok(())).is_err());
    }
    #[test]
    fn concurrent_creators_can_only_publish_one_directory() {
        let _guard = file_store_test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(tmp.path()).unwrap();
        let targets = [(); 2].map(|_| anchor(&path, "shared", &|_| Ok(())).unwrap().directory);
        let barrier = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            targets
                .each_ref()
                .map(|target| {
                    let barrier = &barrier;
                    let path = path.to_str().unwrap();
                    scope.spawn(move || {
                        barrier.wait();
                        create(target, path, "shared", None, || Ok(())).0
                    })
                })
                .map(|thread| thread.join().unwrap())
        });
        assert_eq!(results.iter().filter(|c| **c == Class::Verified).count(), 1);
        assert_eq!(results.iter().filter(|c| **c == Class::Failed).count(), 1);
        assert_eq!(std::fs::read_dir(path).unwrap().count(), 1);
    }

    #[test]
    fn parent_replacement_or_lost_lease_writes_nothing() {
        let _guard = file_store_test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(tmp.path()).unwrap().join("parent");
        std::fs::create_dir(&path).unwrap();
        let new_anchor = || anchor(&path, "output", &|_| Ok(())).unwrap().directory;
        assert_eq!(
            create(
                &new_anchor(),
                path.to_str().unwrap(),
                "output",
                None,
                || Err(refused())
            )
            .0,
            Class::Failed
        );
        let target = new_anchor();
        let old = path.with_file_name("old");
        std::fs::rename(&path, &old).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            create(&target, path.to_str().unwrap(), "output", None, || Ok(())).0,
            Class::Failed
        );
        assert!(!old.join("output").exists() && !path.join("output").exists());
    }
}
