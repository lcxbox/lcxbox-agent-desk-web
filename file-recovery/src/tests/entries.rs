//! Entry pages, diff material, root display paths and command text of
//! records, and the visibility rules that guard them.
use super::snapshot::{Tree, begin, finish, snapshot_request};
use super::*;
use quota::{DeviceQuota, QuotaKey};
use std::{cell::RefCell, fs::File};

const NOW: u64 = 2000;

fn reason(error: &io::Error) -> Option<ExportError> {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<ExportError>())
        .copied()
}
fn page(v: &LockedVault, record: &Record) -> io::Result<EntriesPage> {
    v.query_entries(&scope(), &record.conversation, &record.id, 0, NOW)
}
fn versions(v: &LockedVault, record: &Record, entry: u64) -> io::Result<EntryVersions> {
    v.entry_versions(&scope(), &record.conversation, &record.id, entry, NOW)
}
fn text(
    v: &mut LockedVault,
    operation: &str,
    kind: RecordKind,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
) -> Record {
    v.backup(
        request(
            "c",
            operation,
            kind,
            vec![entry("notes.txt", before, after)],
        ),
        0,
        no_quota,
    )
    .unwrap()
}
fn index_json(root: &Path) -> Vec<u8> {
    fs::read(root.join("file-recovery/index.json")).unwrap()
}
fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

// Name, operation, content before and after, expected change.
type TextCase = (
    &'static str,
    RecordKind,
    Option<&'static [u8]>,
    Option<&'static [u8]>,
    ChangeKind,
);

#[test]
fn settled_text_operations_report_their_change_and_diff() {
    let (_root, vault) = fixture();
    let mut v = vault.lock().unwrap();
    let cases: [TextCase; 5] = [
        (
            "edit",
            RecordKind::TextEdit,
            Some(b"a\n"),
            Some(b"b\n"),
            ChangeKind::Modified,
        ),
        (
            "delete",
            RecordKind::TextDelete,
            Some(b"gone\n"),
            None,
            ChangeKind::Deleted,
        ),
        // Restoring a deleted file, and undoing that restore.
        (
            "recreate",
            RecordKind::TextRestore,
            None,
            Some(b"back\n"),
            ChangeKind::Added,
        ),
        (
            "undo",
            RecordKind::TextRestore,
            Some(b"back\n"),
            None,
            ChangeKind::Deleted,
        ),
        // An empty file is a version, not a deletion.
        (
            "empty",
            RecordKind::TextRestore,
            Some(b"x\n"),
            Some(b""),
            ChangeKind::Modified,
        ),
    ];
    for (operation, kind, before, after, change) in cases {
        let record = text(&mut v, operation, kind, before, after);
        commit(&mut v, &record);
        let page = page(&v, &record).unwrap();
        assert_eq!(page.record_state, ChangeState::Succeeded);
        assert!(page.root_paths.is_empty());
        let summary = &page.entries[0];
        assert_eq!(summary.change, Some(change), "{operation}");
        assert!(summary.protected && summary.diff_available);
        assert_eq!(summary.size, None);
        assert_eq!(summary.export_available, before.is_some());
        let versions = versions(&v, &record, 0).unwrap();
        assert_eq!(versions.change, change);
        assert_eq!(versions.rel_path, "notes.txt");
        assert_eq!(versions.before.as_deref().map(str::as_bytes), before);
        assert_eq!(versions.after.as_deref().map(str::as_bytes), after);
    }
}

#[test]
fn unsettled_text_operations_only_export() {
    let (_root, vault) = fixture();
    let mut v = vault.lock().unwrap();
    // BackupReady and CommitIntent: paging and diffs wait, export does not.
    let record = text(
        &mut v,
        "ready",
        RecordKind::TextEdit,
        Some(b"a\n"),
        Some(b"b\n"),
    );
    for next in [None, Some(ChangeState::CommitIntent)] {
        if let Some(next) = next {
            v.transition(&scope(), &record.id, next).unwrap();
        }
        let busy = page(&v, &record).unwrap_err();
        assert_eq!(reason(&busy), Some(ExportError::Preparing));
        let busy = versions(&v, &record, 0).unwrap_err();
        assert_eq!(reason(&busy), Some(ExportError::Preparing));
        assert_eq!(before_of(&v, &record), b"a\n");
        assert!(
            v.export_chunk(
                &mut ExportCache::new(),
                &scope(),
                "c",
                &record.id,
                0,
                0,
                NOW
            )
            .is_ok()
        );
    }
    // A lost commit outcome and an aborted change: listed, without a change.
    let unknown = record;
    let aborted = text(
        &mut v,
        "aborted",
        RecordKind::TextEdit,
        Some(b"c\n"),
        Some(b"d\n"),
    );
    v.transition(&scope(), &aborted.id, ChangeState::Aborted)
        .unwrap();
    v.recover_interrupted(NOW).unwrap();
    assert_eq!(
        v.record(&scope(), &unknown.id).unwrap().change,
        ChangeState::OutcomeUnknown
    );
    for record in [&unknown, &aborted] {
        let summary = page(&v, record).unwrap().entries.remove(0);
        assert_eq!(summary.change, None);
        assert!(!summary.diff_available);
        assert!(summary.export_available);
        assert_eq!(
            versions(&v, record, 0).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}

#[test]
fn visibility_is_decided_before_entries_are_read() {
    let (_root, vault) = fixture();
    let mut v = vault.lock().unwrap();
    let contents: Vec<Vec<u8>> = (0..120).map(|i| format!("{i}\n").into_bytes()).collect();
    let names: Vec<String> = (0..120).map(|i| format!("f{i:03}.txt")).collect();
    let paged = multi(
        &mut v,
        "c",
        "paged",
        names
            .iter()
            .zip(&contents)
            .map(|(name, content)| entry(name, Some(content), None))
            .collect(),
    );
    commit(&mut v, &paged);
    let edit = save(&mut v, "c", "edit");
    commit(&mut v, &edit);
    assert_eq!(page(&v, &paged).unwrap().next_offset, Some(100));
    assert!(versions(&v, &edit, 0).is_ok());
    // A discard was requested but its material is not yet removed.
    for record in [&paged, &edit] {
        v.ledger
            .records
            .get_mut(&record.id)
            .unwrap()
            .discard_requested = true;
    }
    let next = v.query_entries(&scope(), "c", &paged.id, 100, NOW);
    assert_eq!(reason(&next.unwrap_err()), Some(ExportError::Cleaning));
    assert_eq!(
        reason(&versions(&v, &edit, 0).unwrap_err()),
        Some(ExportError::Cleaning)
    );
    for record in [&paged, &edit] {
        v.ledger
            .records
            .get_mut(&record.id)
            .unwrap()
            .discard_requested = false;
    }
    // Expiry, with the unknown-outcome exception; hosts recheck it before
    // delivering.
    let expiry = edit.expires_at_ms;
    let expired = v.query_entries(&scope(), "c", &edit.id, 0, expiry);
    assert_eq!(reason(&expired.unwrap_err()), Some(ExportError::Expired));
    assert!(v.ensure_unexpired(&edit.id, expiry - 1).is_ok());
    assert_eq!(
        reason(&v.ensure_unexpired(&edit.id, expiry).unwrap_err()),
        Some(ExportError::Expired)
    );
    v.ledger.records.get_mut(&edit.id).unwrap().change = ChangeState::OutcomeUnknown;
    assert!(v.query_entries(&scope(), "c", &edit.id, 0, expiry).is_ok());
    assert!(v.ensure_unexpired(&edit.id, expiry).is_ok());
    // Other scopes see nothing; the local owner sees every scope.
    let other = Scope {
        authority: "central-b".into(),
        ..scope()
    };
    let foreign = v.query_entries(&other, "c", &edit.id, 0, NOW);
    assert_eq!(
        reason(&foreign.unwrap_err()),
        Some(ExportError::Unavailable)
    );
    let foreign = v.entry_versions(&other, "c", &edit.id, 0, NOW);
    assert_eq!(
        reason(&foreign.unwrap_err()),
        Some(ExportError::Unavailable)
    );
    assert_eq!(
        v.local_entries(&paged.id, 100, NOW).unwrap().entries.len(),
        20
    );
    assert_eq!(v.local_entries(&edit.id, 0, NOW).unwrap().total, 1);
    assert!(v.local_entries(&"0".repeat(64), 0, NOW).is_err());
    // Purged, and deleted conversations.
    v.discard(&scope(), "c", &paged.id, NOW).unwrap();
    assert_eq!(
        reason(&page(&v, &paged).unwrap_err()),
        Some(ExportError::Cleaned)
    );
    v.delete_conversation(&scope(), "c", NOW).unwrap();
    assert_eq!(
        reason(&v.local_entries(&edit.id, 0, NOW).unwrap_err()),
        Some(ExportError::Unavailable)
    );
}

#[test]
fn restore_records_expose_diffs_only_for_confirmed_changes() {
    let (_root, vault) = fixture();
    let mut v = vault.lock().unwrap();
    let restore = multi(
        &mut v,
        "c",
        "restore",
        vec![
            entry("a.txt", Some(b"a"), None),
            entry("b.txt", Some(b"b"), None),
        ],
    );
    let busy = page(&v, &restore).unwrap_err();
    assert_eq!(reason(&busy), Some(ExportError::Preparing));
    v.transition(&scope(), &restore.id, ChangeState::CommitIntent)
        .unwrap();
    v.record_restore_step(&scope(), &restore.id, 0, None)
        .unwrap();
    v.recover_interrupted(NOW).unwrap();
    let unknown = page(&v, &restore).unwrap();
    assert_eq!(unknown.record_state, ChangeState::OutcomeUnknown);
    assert_eq!(unknown.entries.len(), 1);
    assert_eq!(unknown.entries[0].rel_path, "a.txt");
    assert!(
        v.restore_targets(&scope(), "c", &restore.id, None, NOW)
            .unwrap()
            .is_empty()
    );
    let applied = multi(
        &mut v,
        "c",
        "applied",
        vec![entry("c.txt", Some(b"c"), None)],
    );
    commit(&mut v, &applied);
    for summary in unknown.entries {
        assert_eq!(summary.change, None);
        assert!(!summary.protected && !summary.diff_available);
        assert!(summary.export_available);
    }
    let applied_page = page(&v, &applied).unwrap();
    let summary = &applied_page.entries[0];
    assert_eq!(summary.change, Some(ChangeKind::Deleted));
    assert!(summary.protected && summary.diff_available && summary.export_available);
    assert_eq!(
        versions(&v, &applied, 0).unwrap().before.as_deref(),
        Some("c")
    );
}

fn roots<'a>(handles: &'a [File], paths: &[Option<&'a str>]) -> Vec<SnapshotRoot<'a>> {
    const IDENTITIES: [&str; 2] = ["root-a", "root-b"];
    handles
        .iter()
        .zip(paths)
        .zip(IDENTITIES)
        .map(
            |((directory, display_path), directory_identity)| SnapshotRoot {
                directory,
                directory_identity,
                display_path: *display_path,
            },
        )
        .collect()
}
fn begin_paths(
    vault: &Vault,
    executor: &Executor,
    handles: &[File],
    paths: &[Option<&str>],
    operation: &str,
    command: Option<&str>,
) -> io::Result<PendingSnapshot> {
    let mut request = snapshot_request(
        executor,
        "c",
        operation,
        roots(handles, paths),
        ScanLimits::default(),
    );
    request.command = command;
    match vault.begin_snapshot(request, no_quota)? {
        SnapshotBegin::Taken(pending) => Ok(pending),
        SnapshotBegin::Skipped(reason) => panic!("snapshot skipped: {reason:?}"),
    }
}

#[test]
fn command_snapshot_entries_carry_roots_paths_and_their_own_diffs() {
    let (root_dir, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let (one, two) = (Tree::new(), Tree::new());
    one.write("same.txt", b"one 1\n");
    one.write("image.bin", &[0, 1, 2]);
    two.write("same.txt", b"two 1\n");
    let handles = [one.handle(), two.handle()];
    let paths = [Some("/dev/root-one-marker"), None];
    let pending = begin_paths(
        &vault,
        &executor,
        &handles,
        &paths,
        "op",
        Some("echo command-marker"),
    )
    .unwrap();
    {
        let v = vault.lock().unwrap();
        let busy = v.query_entries(&scope(), "c", pending.record_id(), 0, NOW);
        assert_eq!(reason(&busy.unwrap_err()), Some(ExportError::Preparing));
    }
    one.write("same.txt", b"one 2\n");
    one.write("image.bin", &[0, 1, 3]);
    two.write("same.txt", b"two 2\n");
    let record = finish(&vault, pending).0.unwrap();
    let v = vault.lock().unwrap();
    assert_eq!(record.command.as_deref(), Some("echo command-marker"));
    let listed = page(&v, &record).unwrap();
    assert_eq!(listed.record_state, ChangeState::Completed);
    assert_eq!(
        listed.root_paths,
        [Some("/dev/root-one-marker".into()), None]
    );
    let summary: Vec<_> = listed
        .entries
        .iter()
        .map(|e| {
            (
                e.index,
                e.root,
                e.rel_path.as_str(),
                e.change,
                e.protected,
                e.diff_available,
                e.export_available,
            )
        })
        .collect();
    let modified = Some(ChangeKind::Modified);
    assert_eq!(
        summary,
        [
            (0, 0, "image.bin", modified, false, false, false),
            (1, 0, "same.txt", modified, true, true, true),
            (2, 1, "same.txt", modified, true, true, true),
        ]
    );
    assert_eq!(listed.entries[0].size, Some(3));
    // Same-named files of the two roots keep their own content.
    for (index, before, after) in [(1, "one 1\n", "one 2\n"), (2, "two 1\n", "two 2\n")] {
        let versions = versions(&v, &record, index).unwrap();
        assert_eq!(versions.root, index as u32 - 1);
        assert_eq!(versions.before.as_deref(), Some(before));
        assert_eq!(versions.after.as_deref(), Some(after));
        let material = v
            .entry_material(&scope(), "c", &record.id, index, NOW)
            .unwrap();
        assert_eq!(material.before.unwrap(), before.as_bytes());
    }
    assert_eq!(
        versions(&v, &record, 0).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert!(versions(&v, &record, 3).is_err());
    // The path lives in the entry table, the command in the ledger.
    let index = index_json(root_dir.path());
    assert!(!contains(&index, "root-one-marker"));
    assert!(contains(&index, "command-marker"));
    let Entries::Table { sha256, .. } = &record.entries else {
        panic!("a snapshot has an entry table");
    };
    let table = v
        .read_object(&scope().namespace(), &ObjRef::full(sha256.clone()))
        .unwrap();
    assert!(contains(&table, "root-one-marker"));
    drop(v);
    // Bounds of the path and the command.
    let long = "p".repeat(MAX_ROOT_PATH_BYTES + 1);
    let control = "/dev/a\nb";
    for bad in [long.as_str(), control, ""] {
        let refused = begin_paths(&vault, &executor, &handles, &[Some(bad), None], "bad", None);
        assert_eq!(refused.err().unwrap().kind(), io::ErrorKind::InvalidInput);
    }
    let at_bound = "p".repeat(MAX_ROOT_PATH_BYTES);
    let command = "c".repeat(MAX_COMMAND_BYTES + 1);
    let refused = begin_paths(&vault, &executor, &handles, &paths, "long", Some(&command));
    assert_eq!(refused.err().unwrap().kind(), io::ErrorKind::InvalidInput);
    let pending = begin_paths(
        &vault,
        &executor,
        &handles,
        &[Some(&at_bound), None],
        "at-bound",
        Some(&command[..MAX_COMMAND_BYTES]),
    )
    .unwrap();
    two.write("same.txt", b"two 3\n");
    let record = finish(&vault, pending).0.unwrap();
    let v = vault.lock().unwrap();
    assert_eq!(page(&v, &record).unwrap().root_paths[0], Some(at_bound));
}

#[test]
fn an_unknown_snapshot_outcome_lists_its_saved_previous_versions() {
    let (_root, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let tree = Tree::new();
    tree.write("a.txt", b"a 1\n");
    tree.write("image.bin", &[0, 1]);
    let root = tree.handle();
    let pending = begin(&vault, &executor, &root, "c", "lost");
    let id = pending.record_id().to_owned();
    let v = vault.abandon_snapshot(pending, true, NOW).unwrap();
    let record = v.record(&scope(), &id).unwrap().clone();
    let page = page(&v, &record).unwrap();
    assert_eq!(page.record_state, ChangeState::OutcomeUnknown);
    assert_eq!(page.entries.len(), 1);
    let summary = &page.entries[0];
    assert_eq!(summary.rel_path, "a.txt");
    assert_eq!((summary.change, summary.size), (None, None));
    assert!(!summary.diff_available && !summary.protected);
    assert!(summary.export_available);
    assert_eq!(before_of(&v, &record), b"a 1\n");
    assert_eq!(
        versions(&v, &record, 0).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
}

#[test]
fn a_table_too_large_for_its_paths_is_published_without_them() {
    let (_root, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let tree = Tree::new();
    tree.write("a.txt", b"a 1\n");
    let handles = [tree.handle()];
    let path = format!("/{}", "p".repeat(MAX_ROOT_PATH_BYTES - 1));
    let pending = begin_paths(&vault, &executor, &handles, &[Some(&path)], "op", None).unwrap();
    tree.write("a.txt", b"a 2\n");
    // The table fits its bound only without the path.
    backup::TABLE_LIMIT.with(|limit| limit.set(MAX_ROOT_PATH_BYTES));
    let finished = finish(&vault, pending);
    backup::TABLE_LIMIT.with(|limit| limit.set(MAX_TEXT_BYTES));
    let record = finished.0.unwrap();
    assert_eq!(record.change, ChangeState::Completed);
    let v = vault.lock().unwrap();
    assert!(page(&v, &record).unwrap().root_paths.is_empty());
    assert_eq!(before_of(&v, &record), b"a 1\n");
    assert_eq!(
        v.restore_targets(&scope(), "c", &record.id, None, NOW)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_table_whose_paths_do_not_fit_the_quota_is_published_without_them() {
    let (root_dir, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let dir = root_dir.path().join("daemon");
    fs::create_dir(&dir).unwrap();
    let daemon = DeviceQuota::open(&dir).unwrap();
    let (tree, other) = (Tree::new(), Tree::new());
    tree.write("a.txt", b"a 1\n");
    let handles = [tree.handle(), other.handle()];
    // Paths that add more than one billing block to the compressed table.
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut path = || -> String {
        std::iter::once('/')
            .chain((1..MAX_ROOT_PATH_BYTES).map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                char::from(b'!' + (state % 90) as u8)
            }))
            .collect()
    };
    let (first, second) = (path(), path());
    let pending = begin_paths(
        &vault,
        &executor,
        &handles,
        &[Some(&first), Some(&second)],
        "op",
        None,
    )
    .unwrap();
    tree.write("a.txt", b"a 2\n");
    // Accept the after content's batch, refuse the table with the path.
    let totals = RefCell::new(Vec::new());
    let reserve = |record: &Record, bytes: u64| {
        totals.borrow_mut().push(bytes);
        if totals.borrow().len() == 2 {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "quota"));
        }
        daemon
            .lock()
            .unwrap()
            .reserve(&QuotaKey::for_record(record)?, bytes)
    };
    let (mut v, finished) = vault.finish_snapshot(pending, NOW, reserve).unwrap();
    let SnapshotFinish::Taken { record, .. } = finished else {
        panic!("the snapshot was not completed");
    };
    let totals = totals.into_inner();
    assert_eq!(totals.len(), 3);
    assert!(totals[1] >= totals[2] + 4096, "{totals:?}");
    assert_eq!(record.change, ChangeState::Completed);
    assert!(page(&v, &record).unwrap().root_paths.is_empty());
    assert_eq!(before_of(&v, &record), b"a 1\n");
    assert_eq!(
        v.restore_targets(&scope(), "c", &record.id, None, NOW)
            .unwrap()
            .len(),
        1
    );
    let report = v.usage_report();
    daemon
        .lock()
        .unwrap()
        .settle(
            "user-a",
            Some(&QuotaKey::for_record(&record).unwrap()),
            &report,
        )
        .unwrap();
    v.acknowledge_settlement(&report).unwrap();
    assert_eq!(daemon.lock().unwrap().reserved_bytes(), 0);
    assert_eq!(daemon.lock().unwrap().used_bytes(), v.used_bytes());
}

#[test]
fn purging_a_record_removes_its_command_and_keeps_its_fence() {
    let (root_dir, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let tree = Tree::new();
    tree.write("a.txt", b"a 1\n");
    let handles = [tree.handle()];
    let mut ids = Vec::new();
    for operation in ["discarded", "expired"] {
        let command = format!("echo {operation}-marker");
        let pending = begin_paths(
            &vault,
            &executor,
            &handles,
            &[None],
            operation,
            Some(&command),
        )
        .unwrap();
        tree.write("a.txt", operation.as_bytes());
        let record = finish(&vault, pending).0.unwrap();
        ids.push((operation, record));
    }
    let mut v = vault.lock().unwrap();
    let used = v.used_bytes();
    let (_, discarded) = &ids[0];
    let (_, expired) = &ids[1];
    v.discard(&scope(), "c", &discarded.id, NOW).unwrap();
    v.cleanup(expired.expires_at_ms).unwrap();
    assert!(v.used_bytes() < used);
    drop(v);
    let index = index_json(root_dir.path());
    let v = Vault::open(root_dir.path()).unwrap().lock().unwrap();
    for (operation, record) in &ids {
        assert!(!contains(&index, &format!("{operation}-marker")));
        let purged = v.record(&scope(), &record.id).unwrap();
        assert_eq!(purged.material, MaterialState::Purged);
        assert_eq!(purged.command, None);
        assert!(purged.serialized_bytes < record.serialized_bytes);
    }
    drop(v);
    for (operation, _) in &ids {
        let replay = begin_paths(&vault, &executor, &handles, &[None], operation, None);
        assert_eq!(replay.err().unwrap().kind(), io::ErrorKind::AlreadyExists);
    }
}
