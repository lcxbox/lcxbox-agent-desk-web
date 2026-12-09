use super::*;

#[test]
fn classification_uses_whole_path_components_and_preserves_literal_keys() {
    for (root, category) in [
        ("/Users/u/Desktop", "desktop"),
        ("/users/u/desktop", "desktop"),
        ("/Users/u/Documents", "documents"),
        ("/Users/U/DOCUMENTS", "documents"),
        ("/Users/u/Downloads", "downloads"),
        ("/Users/u/Library/Mobile Documents", "icloud_drive"),
        ("/Users/u/Library/CloudStorage/Example", "cloud_storage"),
        ("/Volumes/share", "volume"),
        ("/volumes/Share", "volume"),
    ] {
        for path in [PathBuf::from(root), Path::new(root).join("a/b")] {
            assert_eq!(protected_root(&path), Some((PathBuf::from(root), category)));
        }
    }
    for spelling in [
        "/Users/u/Documents2",
        "/Users/u/Desktop.txt",
        "/home/u/Desktop",
        "/Users/u/Library/CloudStorage",
        "/Volumes",
        "relative",
    ] {
        assert_eq!(protected_root(Path::new(spelling)), None);
    }
    let eperm = std::io::Error::from_raw_os_error(libc::EPERM);
    assert_eq!(
        denied(Path::new("/Users/u/Desktop/x"), &eperm)
            .unwrap()
            .error_code,
        Some(DeskErrorCode::MAC_PRIVACY_ACCESS_DENIED.code())
    );
    assert!(denied(Path::new("/tmp/x"), &eperm).is_none());
    assert!(
        denied(
            Path::new("/Users/u/Desktop"),
            &std::io::Error::from_raw_os_error(libc::EACCES)
        )
        .is_none()
    );
}

#[tokio::test]
async fn timeout_keeps_root_occupied_until_native_access_returns_and_prevents_issue() {
    let registry = Arc::new(Registry::default());
    let (release, blocked) = std::sync::mpsc::channel();
    let (finished, result) = oneshot::channel();
    let root = Path::new("/Volumes/test");
    let first = run_with(
        &registry,
        root,
        "volume",
        Duration::from_millis(100),
        start_thread,
        move |access| {
            blocked.recv().unwrap();
            let late = access.checkpoint(false);
            finished.send(late.clone()).unwrap();
            late?;
            panic!("a late access reached issuance");
        },
    )
    .await;
    assert_eq!(first, Err::<(), _>(pending()));
    let other = run_with(&registry, root, "volume", WAIT, start_thread, |_| {
        panic!("same root opened twice")
    })
    .await;
    assert_eq!(other, Err::<(), _>(pending()));
    release.send(()).unwrap();
    assert_eq!(result.await.unwrap(), Err(pending()));
    tokio::time::timeout(WAIT, async {
        while !registry.roots.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let retry = run_with(&registry, root, "volume", WAIT, start_thread, |access| {
        access.checkpoint(true)?;
        Ok(17)
    })
    .await;
    assert_eq!(retry, Ok(17));
}

#[tokio::test]
async fn queue_uses_occupants_deadline_and_does_not_cancel_issuing_or_replacement() {
    let registry = Arc::new(Registry::default());
    let root = Path::new("/test");
    let budget = Instant::now() + WAIT;
    let first = registry.reserve(root, budget).await.unwrap();
    first.access.start(WAIT).unwrap();
    first.access.checkpoint(true).unwrap();
    assert_eq!(
        registry.reserve(root, Instant::now()).await.err(),
        Some(busy())
    );
    let old_waiter = Arc::clone(&first.access);
    drop(first);
    assert_eq!(
        registry.reserve(root, Instant::now()).await.err(),
        Some(busy())
    );
    let second = registry.reserve(root, budget).await.unwrap();
    assert!(old_waiter.next_deadline().unwrap().is_none());
    second.access.start(Duration::ZERO).unwrap();
    assert_eq!(registry.reserve(root, budget).await.err(), Some(pending()));
    assert_eq!(second.access.checkpoint(true), Err(pending()));
    assert_eq!(second.access.next_deadline(), Err(pending()));
}

#[tokio::test]
async fn never_started_and_capacity_fail_without_opening_and_panic_releases_slot() {
    let registry = Arc::new(Registry::default());
    let budget = Instant::now() + WAIT;
    let mut registrations = Vec::new();
    for i in 0..MAX_ROOTS {
        registrations.push(
            registry
                .reserve(Path::new(&format!("/root{i}")), budget)
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        registry.reserve(Path::new("/extra"), budget).await.err(),
        Some(busy())
    );
    drop(registrations);
    let phase = Access {
        phase: Mutex::new(Phase::Registered(Instant::now())),
        changed: watch::channel(()).0,
    };
    assert_eq!(phase.start(WAIT), Err(busy()));
    assert_eq!(phase.next_deadline(), Err(busy()));
    let result = run_with(
        &registry,
        Path::new("/root"),
        "volume",
        WAIT,
        start_thread,
        |_| -> Result<(), _> { panic!("simulated directory access failure") },
    )
    .await;
    assert_eq!(result.unwrap_err().kind, AgentErrorKind::Internal);
    assert!(registry.roots.lock().unwrap().is_empty());
}

#[tokio::test]
async fn thread_start_failure_releases_root_and_a_delayed_start_cannot_open_it() {
    let root = Path::new("/test");
    let registry = Arc::new(Registry::default());
    let failed: Result<(), _> = run_with(
        &registry,
        root,
        "volume",
        WAIT,
        |_| Err(std::io::Error::other("injected start failure")),
        |_| panic!("opening after failure"),
    )
    .await;
    assert_eq!(failed, Err(busy()));
    assert!(registry.roots.lock().unwrap().is_empty());

    let (task_tx, task_rx) = oneshot::channel();
    let deferred: Result<(), _> = run_with(
        &registry,
        root,
        "volume",
        Duration::from_millis(25),
        |task| {
            task_tx.send(task).ok().unwrap();
            Ok(())
        },
        |_| panic!("opening after budget"),
    )
    .await;
    assert_eq!(deferred, Err(busy()));
    task_rx.await.unwrap()();
    assert!(registry.roots.lock().unwrap().is_empty());
}

#[tokio::test]
async fn issuing_waits_for_persistence_but_another_request_reports_busy() {
    let registry = Arc::new(Registry::default());
    let root = Path::new("/test");
    let (issued, arrived) = oneshot::channel();
    let (release, finish) = std::sync::mpsc::channel();
    let original = run_with(
        &registry,
        root,
        "volume",
        Duration::from_millis(150),
        start_thread,
        move |access| {
            access.checkpoint(true)?;
            issued.send(()).unwrap();
            finish.recv().unwrap();
            Ok("stored")
        },
    );
    let concurrent = async {
        arrived.await.unwrap();
        let err = registry
            .reserve(root, Instant::now() + Duration::from_millis(180))
            .await
            .err();
        release.send(()).unwrap();
        assert_eq!(err, Some(busy()));
    };
    let (result, ()) = tokio::join!(original, concurrent);
    assert_eq!(result, Ok("stored"));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn device_directory_request_waits_for_active_root_and_validates_before_admission() {
    use super::super::file_reference_store::resolve_directory_request;
    // This root exists only in the admission table. Neither request opens a
    // protected directory or changes the user's macOS permission settings.
    let root = PathBuf::from(format!(
        "/Users/directory-test-{}/Documents",
        uuid::Uuid::new_v4()
    ));
    let registration = REGISTRY
        .reserve(&root, Instant::now() + WAIT)
        .await
        .unwrap();
    registration.access.start(Duration::ZERO).unwrap();
    assert_eq!(
        resolve_directory_request(root.join("folder").to_str().unwrap().into())
            .await
            .unwrap_err(),
        pending()
    );
    // Different ASCII case spellings of the same root coalesce on case-insensitive APFS.
    let lowered = root.join("folder").to_str().unwrap().to_ascii_lowercase();
    assert_eq!(
        resolve_directory_request(lowered.as_str().into())
            .await
            .unwrap_err(),
        pending()
    );
    for (parent_path, name) in [
        (root.parent().unwrap(), "Documents"),
        (root.as_path(), "folder"),
    ] {
        use desk_agent_protocol::computer_use::{
            FileDirectoryResolveParams, ObjectKind, ObjectRef,
        };
        let target = FileDirectoryResolveParams::Child {
            parent: ObjectRef {
                token: "unopened".into(),
                snapshot_id: "parent".into(),
                object_kind: ObjectKind::Directory,
                expires_at: String::new(),
            },
            parent_path: parent_path.to_str().unwrap().into(),
            name: name.into(),
        };
        assert_eq!(
            resolve_directory_request(target).await.unwrap_err(),
            pending()
        );
    }
    let bad = root.join("../elsewhere").to_str().unwrap().to_owned();
    assert_eq!(
        resolve_directory_request(bad.as_str().into())
            .await
            .unwrap_err()
            .kind,
        AgentErrorKind::InvalidInput
    );
    drop(registration);
}

#[tokio::test]
async fn fast_requests_for_one_root_all_finish_after_the_first_releases_it() {
    let registry = Arc::new(Registry::default());
    let root = Path::new("/test");
    let slot = registry.reserve(root, Instant::now() + WAIT).await.unwrap();
    let go = || {
        run_with(&registry, root, "volume", WAIT, start_thread, |access| {
            access.checkpoint(true)
        })
    };
    let release = async {
        tokio::task::yield_now().await;
        drop(slot);
    };
    let (a, b, c, ()) = tokio::join!(go(), go(), go(), release);
    assert_eq!((a, b, c), (Ok(()), Ok(()), Ok(())));
    assert!(registry.roots.lock().unwrap().is_empty());
}
