use super::*;
use crate::exec::{ExecContainmentSnapshot, ExecIoMode};
use crate::exec_policy::{ExecLimits, fingerprint_with_io_mode};

fn directory(token: &str) -> ObjectRef {
    ObjectRef {
        token: token.into(),
        snapshot_id: "snap".into(),
        object_kind: ObjectKind::Directory,
        expires_at: String::new(),
    }
}

fn grant(id: &str) -> ExecSnapshotRoot {
    ExecSnapshotRoot::Grant {
        directory_request_id: id.into(),
        directory: directory(&format!("dir-{id}")),
    }
}

fn sha(c: char) -> String {
    std::iter::repeat_n(c, 64).collect()
}

fn change(path: &str, kind: ExecFileChangeKind) -> ExecFileChange {
    let (before, after) = match kind {
        ExecFileChangeKind::Added => (None, Some(sha('b'))),
        ExecFileChangeKind::Modified => (Some(sha('a')), Some(sha('b'))),
        ExecFileChangeKind::Deleted => (Some(sha('a')), None),
    };
    ExecFileChange {
        recreation: None,
        path: path.into(),
        root: 0,
        kind,
        before_sha256: before,
        after_sha256: after,
        size_bytes: 10,
        protected: true,
    }
}

fn report(roots: &[ExecSnapshotRoot]) -> ExecFileChanges {
    ExecFileChanges {
        snapshot: ExecSnapshotOutcome::Taken,
        recovery_id: Some(sha('c')),
        started_at_unix_ms: 1_000,
        finished_at_unix_ms: 2_000,
        roots: roots
            .iter()
            .map(|root| ExecFileChangeRoot {
                root: root.clone(),
                directory: match root {
                    ExecSnapshotRoot::Grant { directory, .. } => directory.clone(),
                    ExecSnapshotRoot::Cwd { .. } => directory("cwd-ref"),
                },
            })
            .collect(),
        changes: vec![
            change("src/a.rs", ExecFileChangeKind::Modified),
            change("new.txt", ExecFileChangeKind::Added),
            change("gone.txt", ExecFileChangeKind::Deleted),
        ],
        truncated: false,
    }
}

#[test]
fn roots_validate_shape_bounds_and_duplicates() {
    ExecSnapshotRoot::validate_all(&[
        ExecSnapshotRoot::Cwd {
            path: "/repo".into(),
        },
        grant("r1"),
    ])
    .unwrap();
    assert!(
        ExecSnapshotRoot::Cwd { path: " ".into() }
            .validate()
            .is_err()
    );
    let mut file_ref = grant("r1");
    if let ExecSnapshotRoot::Grant { directory, .. } = &mut file_ref {
        directory.object_kind = ObjectKind::File;
    }
    assert!(file_ref.validate().is_err());
    assert!(ExecSnapshotRoot::validate_all(&[grant("r1"), grant("r1")]).is_err());
    let many: Vec<_> = (0..=MAX_EXEC_SNAPSHOT_ROOTS)
        .map(|i| grant(&format!("r{i}")))
        .collect();
    assert!(ExecSnapshotRoot::validate_all(&many).is_err());
    assert!(ExecSnapshotRoot::validate_all(&many[..MAX_EXEC_SNAPSHOT_ROOTS]).is_ok());
}

#[test]
fn roots_participate_in_the_fingerprint() {
    let limits = ExecLimits {
        timeout_ms: 1_000,
        max_stdout_bytes: 10,
        max_stderr_bytes: 10,
    };
    let print_with = |roots: &[ExecSnapshotRoot], mode: crate::exec::ExecSandboxMode| {
        fingerprint_with_io_mode(
            "bash",
            &["-lc".into(), "make".into()],
            Some("/repo"),
            &limits,
            &ExecContainmentSnapshot::default(),
            ExecIoMode::NonInteractive,
            roots,
            mode,
            crate::exec::ExecRunMode::Foreground,
        )
    };
    let print =
        |roots: &[ExecSnapshotRoot]| print_with(roots, crate::exec::ExecSandboxMode::Unrestricted);
    let none = print(&[]);
    let cwd = print(&[ExecSnapshotRoot::Cwd {
        path: "/repo".into(),
    }]);
    let grants = print(&[grant("r1")]);
    let other_grant = print(&[grant("r2")]);
    let both = print(&[grant("r1"), grant("r2")]);
    let swapped = print(&[grant("r2"), grant("r1")]);
    // The sandbox mode is fingerprinted, with and without roots.
    let sandboxed = print_with(&[], crate::exec::ExecSandboxMode::Sandboxed);
    let sandboxed_cwd = print_with(
        &[ExecSnapshotRoot::Cwd {
            path: "/repo".into(),
        }],
        crate::exec::ExecSandboxMode::Sandboxed,
    );
    let all = [
        &none,
        &cwd,
        &grants,
        &other_grant,
        &both,
        &swapped,
        &sandboxed,
        &sandboxed_cwd,
    ];
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            assert_ne!(a, b);
        }
    }
    // A rootless plan keeps the fingerprint of the plain helper.
    assert_eq!(
        none,
        crate::exec_policy::fingerprint(
            "bash",
            &["-lc".into(), "make".into()],
            Some("/repo"),
            &limits,
            &ExecContainmentSnapshot::default(),
        )
    );
}

#[test]
fn file_change_report_is_checked_against_the_sealed_roots() {
    let roots = [grant("r1")];
    let valid = report(&roots);
    valid.validate_for(&roots).unwrap();
    // Wrong or reordered roots.
    assert!(valid.validate_for(&[grant("r2")]).is_err());
    assert!(valid.validate_for(&[]).is_err());
    let mut wrong_dir = valid.clone();
    wrong_dir.roots[0].directory = directory("elsewhere");
    assert!(wrong_dir.validate_for(&roots).is_err());
    // A Cwd root takes any device-issued directory reference.
    let cwd = [ExecSnapshotRoot::Cwd {
        path: "/repo".into(),
    }];
    report(&cwd).validate_for(&cwd).unwrap();
    // Paths stay inside their root.
    for path in ["/abs", "../up", "a/../b", "a\\b", "a//b", ""] {
        let mut bad = valid.clone();
        bad.changes[0].path = path.into();
        assert!(bad.validate_for(&roots).is_err(), "{path}");
    }
    // Root index, digest shape and kind/digest consistency.
    let mut bad = valid.clone();
    bad.changes[0].root = 1;
    assert!(bad.validate_for(&roots).is_err());
    let mut bad = valid.clone();
    bad.changes[1].before_sha256 = Some(sha('a'));
    assert!(bad.validate_for(&roots).is_err());
    let mut bad = valid.clone();
    bad.changes[2].before_sha256 = None;
    assert!(bad.validate_for(&roots).is_err());
    bad.changes[2].protected = false;
    bad.validate_for(&roots).unwrap();
    let mut bad = valid.clone();
    bad.changes[0].after_sha256 = Some("x".into());
    assert!(bad.validate_for(&roots).is_err());
    let mut dup = valid.clone();
    dup.changes.push(dup.changes[0].clone());
    assert!(dup.validate_for(&roots).is_err());
    // A skipped snapshot carries no record, roots or changes.
    let skipped = ExecFileChanges {
        snapshot: ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::FileLimit),
        recovery_id: None,
        roots: vec![],
        changes: vec![],
        ..valid.clone()
    };
    skipped.validate_for(&roots).unwrap();
    let mut bad = skipped;
    bad.changes = valid.changes.clone();
    assert!(bad.validate_for(&roots).is_err());
    let mut time = valid.clone();
    time.finished_at_unix_ms = 999;
    assert!(time.validate_for(&roots).is_err());
}

#[test]
fn file_change_report_is_bounded_to_32_kib() {
    let roots = [ExecSnapshotRoot::Cwd {
        path: "/repo".into(),
    }];
    let mut big = report(&roots);
    big.changes = (0..400)
        .map(|i| {
            change(
                &format!("dir/file-{i:04}.txt"),
                ExecFileChangeKind::Modified,
            )
        })
        .collect();
    assert!(serde_json::to_vec(&big).unwrap().len() > MAX_EXEC_FILE_CHANGES_BYTES);
    assert!(big.validate_for(&roots).is_err());
    big.changes.truncate(100);
    big.truncated = true;
    big.validate_for(&roots).unwrap();
}

#[test]
fn exec_output_reports_changes_only_for_rooted_plans() {
    let roots = [grant("r1")];
    let mut output = crate::ExecOutput {
        started: true,
        exit_code: Some(0),
        termination_signal: None,
        failure: None,
        diagnostics: vec![],
        streams: crate::ExecOutputStreams::Split {
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_total_bytes: 0,
            stderr_total_bytes: 0,
        },
        duration_ms: 1,
        redactions: vec![],
        file_changes: None,
    };
    output.validate_file_changes(&[]).unwrap();
    output.validate_file_changes(&roots).unwrap();
    output.file_changes = Some(report(&roots));
    output.validate_file_changes(&roots).unwrap();
    assert!(output.validate_file_changes(&[]).is_err());
    // JSON and wincode both carry the report.
    let json = serde_json::to_string(&output).unwrap();
    assert_eq!(
        serde_json::from_str::<crate::ExecOutput>(&json).unwrap(),
        output
    );
    let config = wincode::config::Configuration::<
        true,
        { wincode::config::PREALLOCATION_SIZE_LIMIT_DISABLED },
    >::new();
    let bytes = wincode::config::serialize(&output, config).unwrap();
    let back: crate::ExecOutput = wincode::config::deserialize(&bytes, config).unwrap();
    assert_eq!(back, output);
}

fn entry(root: &ExecSnapshotRoot, change: ExecFileChange) -> RestoreChangeEntry {
    let ExecSnapshotRoot::Grant { directory, .. } = root else {
        panic!()
    };
    RestoreChangeEntry {
        recreation: change.recreation,
        root: root.clone(),
        authorization_source: RestoreAuthorizationSource::DirectoryGrant,
        target: directory.clone(),
        rel_path: change.path,
        kind: change.kind,
        before_sha256: change.before_sha256,
        after_sha256: change.after_sha256,
        overwrite: None,
    }
}

#[test]
fn restore_entries_bind_root_grant_and_overwrite() {
    let first = entry(&grant("one"), change("same", ExecFileChangeKind::Deleted));
    let mut other = entry(&grant("two"), change("same", ExecFileChangeKind::Deleted));
    other.overwrite = Some(RestoreOverwrite {
        read_call_id: "read".into(),
        sha256: sha('f'),
        file: ObjectRef {
            object_kind: ObjectKind::File,
            ..directory("file")
        },
    });
    let entries = vec![first.clone(), other.clone()];
    validate_restore_changes(&sha('a'), &entries).unwrap();
    assert!(validate_restore_changes("short", &entries).is_err());
    assert!(validate_restore_changes(&sha('a'), &[]).is_err());
    assert!(validate_restore_changes(&sha('a'), &[first.clone(), first.clone()]).is_err());
    let mut unhashed = first.clone();
    unhashed.before_sha256 = None;
    assert!(validate_restore_changes(&sha('a'), &[unhashed]).is_err());
    let mut bad = other.clone();
    bad.authorization_source = RestoreAuthorizationSource::CommandPolicy;
    assert!(validate_restore_changes(&sha('a'), &[bad]).is_err());
    let mut cwd = other.clone();
    cwd.root = ExecSnapshotRoot::Cwd {
        path: "/repo".into(),
    };
    cwd.authorization_source = RestoreAuthorizationSource::CommandPolicy;
    assert!(validate_restore_changes(&sha('a'), std::slice::from_ref(&cwd)).is_err());
    cwd.overwrite = None;
    validate_restore_changes(&sha('a'), std::slice::from_ref(&cwd)).unwrap();
    let mut nested = other.clone();
    nested.rel_path = "folder/same".into();
    assert!(validate_restore_changes(&sha('a'), &[nested]).is_err());
    let action = crate::computer_use::FilePatchAction::RestoreChanges {
        recovery_id: sha('c'),
        entries: entries.clone(),
    };
    action.validate_restore_changes().unwrap();
    assert_eq!(
        crate::computer_use::ComputerActionKind::File(action).required_capability(),
        crate::Capability::FilePatchConfirmed
    );

    let result = |entry: &RestoreChangeEntry, outcome| RestoreChangeResult {
        root: entry.root.clone(),
        authorization_source: entry.authorization_source,
        rel_path: entry.rel_path.clone(),
        outcome,
    };
    let mut applied = change("same", ExecFileChangeKind::Modified);
    applied.root = 1;
    applied.before_sha256 = Some(sha('f'));
    applied.after_sha256 = Some(sha('a'));
    let mut output = RestoreChangesOutput {
        results: vec![
            result(&first, CommandChangeRestoreOutcome::Conflict),
            result(&other, CommandChangeRestoreOutcome::Restored),
        ],
        file_changes: ExecFileChanges {
            changes: vec![applied],
            ..report(&[first.root.clone(), other.root.clone()])
        },
    };
    output.validate_for(&entries).unwrap();
    assert!(output.verified());
    output.results[0].outcome = CommandChangeRestoreOutcome::Revoked;
    assert!(output.validate_for(&entries).is_err());
    output.results[0].outcome = CommandChangeRestoreOutcome::OutcomeUnknown;
    assert!(!output.verified());
    output.validate_for(&entries).unwrap();
    let mut bad = output.clone();
    bad.results.swap(0, 1);
    assert!(bad.validate_for(&entries).is_err());
    let mut bad = output.clone();
    bad.file_changes.changes[0].before_sha256 = None;
    assert!(bad.validate_for(&entries).is_err());
    output.file_changes.changes.clear();
    assert!(output.validate_for(&entries).is_err());
    output.results[0].outcome = CommandChangeRestoreOutcome::Conflict;
    output.results[1].outcome = CommandChangeRestoreOutcome::Conflict;
    assert!(output.validate_for(&entries).is_err());
    output.file_changes.snapshot =
        ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::StorageUnavailable);
    output.file_changes.recovery_id = None;
    output.file_changes.roots.clear();
    output.validate_for(&entries).unwrap();
}

#[test]
fn notice_lists_fixed_limits_and_gaps() {
    let notice = ExecSnapshotNotice::new(vec![ExecSnapshotRootLabel {
        kind: ExecSnapshotRootKind::Grant,
        path: "/repo".into(),
    }]);
    assert_eq!(notice.max_files, 20_000);
    assert_eq!(notice.scan_time_limit_ms, 10_000);
    assert_eq!(notice.max_file_bytes, 16 * 1024 * 1024);
    assert!(notice.excluded_names.iter().any(|name| name == ".git"));
    assert!(notice.unprotected.contains(&ExecSnapshotGap::OutsideRoots));
    assert_eq!(EXEC_SNAPSHOT_TIME_BUDGET_MS, 20_000);
}
