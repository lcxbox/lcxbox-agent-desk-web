use super::snapshot::{Tree, begin, finish};
use super::*;
use std::io::Write;

/// The worker side of `restore_command_changes`: check every target's
/// current hash, then back up and write the matching files.
fn restore(
    vault: &Vault,
    tree: &Tree,
    source: &str,
    paths: Option<&[(u32, &str)]>,
    operation: &str,
) -> (Record, Vec<RestoreTarget>, Vec<bool>) {
    let mut v = vault.lock().unwrap();
    let targets = v
        .restore_targets(&scope(), "c", source, paths, 3000)
        .unwrap();
    let mut contents = Vec::new();
    let mut matched = Vec::new();
    for target in &targets {
        let current = fs::read(tree.path(&target.path)).ok();
        if current.as_deref().map(hash) != target.expected_sha256 {
            continue;
        }
        let restored = v
            .entry_material(&scope(), "c", source, target.index, 3000)
            .unwrap()
            .before;
        assert_eq!(restored.as_deref().map(hash), target.restored_sha256);
        contents.push((target.index, current, restored));
        matched.push(target.clone());
    }
    let record = v
        .begin_restore(
            RestoreRequest {
                scope: scope(),
                conversation: "c",
                operation,
                generation: "generation",
                source,
                files: contents
                    .iter()
                    .map(|(index, current, restored)| RestoreFile {
                        metadata: None,
                        index: *index,
                        current: current.as_deref(),
                        restored: restored.as_deref(),
                    })
                    .collect(),
                now_ms: 3000,
            },
            0,
            no_quota,
        )
        .unwrap();
    assert_eq!(record.change, ChangeState::BackupReady);
    v.transition(&scope(), &record.id, ChangeState::CommitIntent)
        .unwrap();
    let root = tree.handle();
    let mut applied = Vec::new();
    for (target, (_, _, restored)) in matched.iter().zip(&contents) {
        let path = tree.path(&target.path);
        match (target.kind, restored) {
            (ChangeKind::Added, None) => fs::remove_file(path).unwrap(),
            (ChangeKind::Modified, Some(content)) => fs::write(path, content).unwrap(),
            (ChangeKind::Deleted, Some(content)) => {
                let parent = target.path.rsplit_once('/').map(|(parent, _)| parent);
                if let Some(parent) = parent {
                    create_directories(&root, parent).unwrap();
                }
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .unwrap()
                    .write_all(content)
                    .unwrap();
            }
            other => panic!("unexpected restore shape {other:?}"),
        }
        applied.push(true);
    }
    let finished = v
        .finish_restore(
            &scope(),
            &record.id,
            &vec![RestoreSettlement::Restored; applied.len()],
            3001,
        )
        .unwrap();
    (finished, targets, applied)
}

fn command(vault: &Vault, executor: &Executor, tree: &Tree) -> Record {
    tree.write("a.txt", b"a 1\n");
    tree.write("sub/dir/b.txt", b"b 1\n");
    tree.write("keep.txt", b"keep\n");
    let root = tree.handle();
    let pending = begin(vault, executor, &root, "c", "command");
    tree.write("a.txt", b"a 2\n");
    fs::remove_dir_all(tree.path("sub")).unwrap();
    tree.write("c.txt", b"c 2\n");
    finish(vault, pending).0.unwrap()
}

#[test]
fn restoring_command_changes_recreates_parents_and_can_be_undone() {
    let (_root, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let tree = Tree::new();
    let record = command(&vault, &executor, &tree);
    let (restored, targets, _) = restore(&vault, &tree, &record.id, None, "restore");
    assert_eq!(
        targets
            .iter()
            .map(|target| (target.path.as_str(), target.kind))
            .collect::<Vec<_>>(),
        vec![
            ("a.txt", ChangeKind::Modified),
            ("c.txt", ChangeKind::Added),
            ("sub/dir/b.txt", ChangeKind::Deleted),
        ]
    );
    assert_eq!(restored.change, ChangeState::Succeeded);
    assert_eq!(restored.kind, RecordKind::CommandRestore);
    assert_eq!(fs::read(tree.path("a.txt")).unwrap(), b"a 1\n");
    assert!(!tree.path("c.txt").exists());
    assert_eq!(fs::read(tree.path("sub/dir/b.txt")).unwrap(), b"b 1\n");
    // The restore is itself restorable, with the inverse changes.
    let (undone, undo_targets, _) = restore(&vault, &tree, &restored.id, None, "undo");
    assert_eq!(
        undo_targets
            .iter()
            .map(|target| (target.path.as_str(), target.kind))
            .collect::<Vec<_>>(),
        vec![
            ("a.txt", ChangeKind::Modified),
            ("c.txt", ChangeKind::Deleted),
            ("sub/dir/b.txt", ChangeKind::Added),
        ]
    );
    assert_eq!(undone.entry_count(), 3);
    assert_eq!(fs::read(tree.path("a.txt")).unwrap(), b"a 2\n");
    assert_eq!(fs::read(tree.path("c.txt")).unwrap(), b"c 2\n");
    assert!(!tree.path("sub/dir/b.txt").exists());
}

#[test]
fn selected_paths_and_conflicts_restore_only_matching_files() {
    let (_root, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let tree = Tree::new();
    let record = command(&vault, &executor, &tree);
    // Someone changed c.txt after the command: it no longer matches.
    tree.write("c.txt", b"user edit\n");
    let (restored, targets, applied) = restore(
        &vault,
        &tree,
        &record.id,
        Some(&[(0, "a.txt"), (0, "c.txt"), (0, "missing.txt")]),
        "restore",
    );
    assert_eq!(targets.len(), 2);
    assert_eq!(applied, vec![true]);
    assert_eq!(restored.entry_count(), 1);
    assert_eq!(fs::read(tree.path("a.txt")).unwrap(), b"a 1\n");
    assert_eq!(fs::read(tree.path("c.txt")).unwrap(), b"user edit\n");
    assert!(!tree.path("sub").exists());
}

#[test]
fn skipped_writes_are_dropped_from_the_restore_record() {
    let (_root, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let tree = Tree::new();
    let record = command(&vault, &executor, &tree);
    let mut v = vault.lock().unwrap();
    let targets = v
        .restore_targets(&scope(), "c", &record.id, None, 3000)
        .unwrap();
    let a = fs::read(tree.path("a.txt")).unwrap();
    let a_before = v
        .entry_material(&scope(), "c", &record.id, targets[0].index, 3000)
        .unwrap()
        .before
        .unwrap();
    let c = fs::read(tree.path("c.txt")).unwrap();
    let files = vec![
        RestoreFile {
            metadata: None,
            index: targets[0].index,
            current: Some(&a),
            restored: Some(&a_before),
        },
        RestoreFile {
            metadata: None,
            index: targets[1].index,
            current: Some(&c),
            restored: None,
        },
    ];
    let request = |files| RestoreRequest {
        scope: scope(),
        conversation: "c",
        operation: "restore",
        generation: "generation",
        source: &record.id,
        files,
        now_ms: 3000,
    };
    // A file's shape must match its recorded change.
    let wrong = vec![RestoreFile {
        metadata: None,
        index: targets[1].index,
        current: None,
        restored: Some(b"x"),
    }];
    assert!(v.begin_restore(request(wrong), 0, no_quota).is_err());
    let record = v.begin_restore(request(files), 0, no_quota).unwrap();
    v.transition(&scope(), &record.id, ChangeState::CommitIntent)
        .unwrap();
    let finished = v
        .finish_restore(
            &scope(),
            &record.id,
            &[RestoreSettlement::Unchanged, RestoreSettlement::Restored],
            3001,
        )
        .unwrap();
    assert_eq!(finished.change, ChangeState::Succeeded);
    let page = v.query_entries(&scope(), "c", &record.id, 0, 3002).unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.entries[0].rel_path, "c.txt");
    assert_eq!(page.entries[0].change, Some(ChangeKind::Deleted));
    assert!(page.entries[0].diff_available);
    // Nothing applied: the record is aborted.
    let other = v
        .begin_restore(
            RestoreRequest {
                operation: "restore-2",
                ..request(vec![RestoreFile {
                    metadata: None,
                    index: targets[0].index,
                    current: Some(&a),
                    restored: Some(&a_before),
                }])
            },
            0,
            no_quota,
        )
        .unwrap();
    v.transition(&scope(), &other.id, ChangeState::CommitIntent)
        .unwrap();
    let aborted = v
        .finish_restore(&scope(), &other.id, &[RestoreSettlement::Unchanged], 3002)
        .unwrap();
    assert_eq!(aborted.change, ChangeState::Aborted);
}

#[test]
fn creating_restore_parents_never_follows_links() {
    let tree = Tree::new();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), tree.path("escape")).unwrap();
    let root = tree.handle();
    assert!(create_directories(&root, "escape/inner").is_err());
    assert!(!outside.path().join("inner").exists());
    tree.write("file", b"x");
    assert!(create_directories(&root, "file/inner").is_err());
    for invalid in ["", "/abs", "a/../b", "a//b"] {
        assert!(create_directories(&root, invalid).is_err());
    }
    let created = create_directories(&root, "new/nested/dir").unwrap();
    assert!(created.metadata().unwrap().is_dir());
    assert!(tree.path("new/nested/dir").is_dir());
    // Existing directories are reused.
    create_directories(&root, "new/nested").unwrap();
}

#[test]
fn overwritten_deletion_records_the_actual_displaced_content() {
    let (_root, vault) = fixture();
    let mut vault = vault.lock().unwrap();
    let original = vault
        .backup(
            request(
                "c",
                "delete",
                RecordKind::TextDelete,
                vec![entry("notes.txt", Some(b"A"), None)],
            ),
            0,
            no_quota,
        )
        .unwrap();
    commit(&mut vault, &original);
    let targets = vault
        .restore_targets(&scope(), "c", &original.id, None, 3000)
        .unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].expected_sha256, None);
    let restored = vault
        .begin_restore(
            RestoreRequest {
                scope: scope(),
                conversation: "c",
                operation: "overwrite",
                generation: "generation",
                source: &original.id,
                files: vec![RestoreFile {
                    index: 0,
                    current: Some(b"B"),
                    restored: Some(b"A"),
                    metadata: Some(br#"{"mode":416}"#),
                }],
                now_ms: 3001,
            },
            0,
            no_quota,
        )
        .unwrap();
    vault
        .transition(&scope(), &restored.id, ChangeState::CommitIntent)
        .unwrap();
    vault
        .finish_restore(&scope(), &restored.id, &[RestoreSettlement::Restored], 3002)
        .unwrap();
    let inverse = vault
        .restore_targets(&scope(), "c", &restored.id, None, 3003)
        .unwrap();
    assert_eq!(inverse[0].kind, ChangeKind::Modified);
    assert_eq!(inverse[0].restored_sha256, Some(hash(b"B")));
    assert_eq!(inverse[0].expected_sha256, Some(hash(b"A")));
    let material = vault
        .entry_material(&scope(), "c", &restored.id, 0, 3003)
        .unwrap();
    assert_eq!(material.before.as_deref(), Some(b"B".as_slice()));
    assert_eq!(
        material.metadata.as_deref(),
        Some(br#"{"mode":416}"#.as_slice())
    );
}

#[test]
fn only_confirmed_members_of_a_partial_restore_can_be_restored_again() {
    let (_root, vault) = fixture();
    let mut vault = vault.lock().unwrap();
    let input = vec![
        entry("done", Some(b"A"), None),
        entry("unknown", Some(b"B"), None),
        entry("failed", Some(b"C"), None),
    ];
    let record = multi(&mut vault, "c", "partial", input);
    vault
        .transition(&scope(), &record.id, ChangeState::CommitIntent)
        .unwrap();
    let confirmed = vault
        .finish_restore(
            &scope(),
            &record.id,
            &[
                RestoreSettlement::Restored,
                RestoreSettlement::Unknown,
                RestoreSettlement::Unchanged,
            ],
            3000,
        )
        .unwrap();
    assert_eq!(confirmed.entry_count(), 2);
    assert_eq!(confirmed.change, ChangeState::OutcomeUnknown);
    assert_eq!(vault.unknown_outcome_count(Some(&scope())), 1);
    assert_eq!(
        vault
            .oldest_pending_record(Some(&scope()), Some("c"))
            .map(|r| r.id),
        Some(record.id.clone())
    );
    let targets = vault
        .restore_targets(&scope(), "c", &record.id, None, 3001)
        .unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].path, "done");
    assert!(!targets[0].requires_overwrite);
    // Expiry cleanup must not purge a partial restore that still holds an unknown outcome.
    vault.cleanup(confirmed.expires_at_ms + 1).unwrap();
    let unknown = vault
        .entry_material(&scope(), "c", &record.id, 1, confirmed.expires_at_ms + 1)
        .unwrap();
    assert_eq!(unknown.entry.rel_path, "unknown");
    assert_eq!(unknown.before.as_deref(), Some(b"B".as_slice()));
}

#[test]
fn unknown_text_changes_require_overwrite_and_unknown_creation_is_ineligible() {
    let (_root, vault) = fixture();
    let mut vault = vault.lock().unwrap();
    let edit = vault
        .backup(edit("c", "edit", b"A", b"B"), 0, no_quota)
        .unwrap();
    let create = vault
        .backup(
            request(
                "c",
                "create",
                RecordKind::TextCreate,
                vec![entry("new.txt", None, Some(b"B"))],
            ),
            0,
            no_quota,
        )
        .unwrap();
    for record in [&edit, &create] {
        vault
            .transition(&scope(), &record.id, ChangeState::CommitIntent)
            .unwrap();
        vault
            .finish(&scope(), &record.id, ChangeState::OutcomeUnknown)
            .unwrap();
    }
    assert!(
        vault
            .restore_targets(&scope(), "c", &edit.id, None, 3000)
            .unwrap()[0]
            .requires_overwrite
    );
    assert!(
        vault
            .restore_targets(&scope(), "c", &create.id, None, 3000)
            .is_err()
    );
    let page = vault
        .query_entries(&scope(), "c", &create.id, 0, 3000)
        .unwrap();
    assert!(!page.entries[0].protected);
    assert!(!page.entries[0].diff_available);
}

#[test]
fn changed_displaced_content_aborts_the_batch_before_commit_intent() {
    let (_dir, vault) = fixture();
    let mut v = vault.lock().unwrap();
    let original = v
        .backup(
            request(
                "c",
                "remove",
                RecordKind::TextDelete,
                vec![entry("a", Some(b"A"), None)],
            ),
            0,
            no_quota,
        )
        .unwrap();
    commit(&mut v, &original);
    let selected = RestoreFile {
        index: 0,
        current: Some(b"B"),
        restored: Some(b"A"),
        metadata: None,
    }
    .select()
    .unwrap();
    let mut reads = 0;
    let reserved = std::cell::Cell::new(false);
    let result = v.begin_restore_streamed(
        RestoreRequest {
            scope: scope(),
            conversation: "c",
            operation: "retry",
            generation: "generation",
            source: &original.id,
            files: vec![selected],
            now_ms: 3001,
        },
        0,
        |record, bytes| {
            assert_eq!(record.change, ChangeState::Preparing);
            assert!(bytes > 0);
            reserved.set(true);
            Ok(())
        },
        |position| {
            assert_eq!(position, 0);
            reads += 1;
            Ok(RestoreContents {
                current: Some(if reserved.get() {
                    b"C".to_vec()
                } else {
                    b"B".to_vec()
                }),
                metadata: None,
            })
        },
    );
    assert!(result.is_err());
    assert_eq!(reads, 2);
    assert_eq!(
        v.operation_record(&scope(), "c", "retry")
            .unwrap()
            .unwrap()
            .change,
        ChangeState::Aborted
    );
    assert_eq!(
        v.entry_material(&scope(), "c", &original.id, 0, 3002)
            .unwrap()
            .before
            .unwrap(),
        b"A"
    );
}

#[cfg(unix)]
#[test]
fn interrupted_restore_cleans_only_registered_stage_and_keeps_prior_member() {
    use std::os::unix::fs::MetadataExt;
    let (_dir, vault) = fixture();
    let tree = tempfile::tempdir().unwrap();
    let mut v = vault.lock().unwrap();
    let batch = multi(
        &mut v,
        "c",
        "stage-restore",
        vec![
            entry("one", Some(b"a"), None),
            entry("two", Some(b"b"), None),
            entry("three", Some(b"c"), None),
        ],
    );
    let id = &batch.id;
    v.transition(&scope(), id, ChangeState::CommitIntent)
        .unwrap();
    v.record_restore_step(&scope(), id, 0, None).unwrap();
    v.record_restore_step(&scope(), id, 0, Some(RestoreSettlement::Restored))
        .unwrap();
    v.record_restore_step(&scope(), id, 1, None).unwrap();
    let stat = tree.path().metadata().unwrap();
    let tx =
        TransactionPlan::unix(tree.path().to_str().unwrap(), stat.dev(), stat.ino(), 0).unwrap();
    v.plan_restore_stage(&scope(), id, 1, tx).unwrap();
    let stage = tree
        .path()
        .join(v.transaction_directory(&scope(), id).unwrap());
    fs::create_dir(&stage).unwrap();
    let file = stage.join("replacement");
    fs::write(&file, b"private").unwrap();
    v.register_transaction(
        &scope(),
        id,
        stage.metadata().unwrap().ino(),
        Some(file.metadata().unwrap().ino()),
    )
    .unwrap();
    drop(v);
    let mut v = vault.lock().unwrap();
    v.recover_interrupted(3000).unwrap();
    assert!(!stage.exists());
    let record = v.record(&scope(), id).unwrap();
    assert!(record.transaction.is_none());
    assert_eq!(record.entry_count(), 2);
    assert_eq!(record.change, ChangeState::OutcomeUnknown);
    let targets = v.restore_targets(&scope(), "c", id, None, 3001).unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].path, "one");
    assert!(v.record_restore_step(&scope(), id, 1, None).is_err());
}
