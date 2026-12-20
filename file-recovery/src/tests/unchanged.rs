//! Command snapshots without changes: the record is removed, the latest
//! manifests move to the pre-run manifests when that is affordable, and
//! settlement, reconciliation, sweeps and later backups stay consistent.
use super::snapshot::{Tree, begin, finish, reads, snapshot_request};
use super::*;
use crate::snapshot::ManifestPointer;
use quota::{DeviceQuota, QuotaKey};
use std::{cell::Cell, fs::File};

fn daemon(root: &Path) -> DeviceQuota {
    let dir = root.join("daemon");
    fs::create_dir_all(&dir).unwrap();
    DeviceQuota::open(&dir).unwrap()
}
fn reserve(daemon: &DeviceQuota, record: &Record, bytes: u64) -> io::Result<()> {
    daemon
        .lock()
        .unwrap()
        .reserve(&QuotaKey::for_record(record)?, bytes)
}
/// The worker's settlement of an operation by its identity.
fn settle(daemon: &DeviceQuota, v: &mut LockedVault, conversation: &str, operation: &str) {
    let report = v.usage_report();
    let key = QuotaKey::new(&scope(), conversation, operation, 0).unwrap();
    daemon
        .lock()
        .unwrap()
        .settle("user-a", Some(&key), &report)
        .unwrap();
    v.acknowledge_settlement(&report).unwrap();
}
fn pointer(v: &LockedVault, conversation: &str, root: &str) -> Option<ManifestPointer> {
    v.ledger
        .manifests
        .values()
        .find(|pointer| pointer.conversation == conversation && pointer.directory_identity == root)
        .cloned()
}
fn roots<'a>(handles: &'a [File], identities: &'a [String]) -> Vec<SnapshotRoot<'a>> {
    handles
        .iter()
        .zip(identities)
        .map(|(directory, identity)| SnapshotRoot {
            directory,
            directory_identity: identity,
            display_path: None,
        })
        .collect()
}
fn taken(begun: SnapshotBegin) -> PendingSnapshot {
    match begun {
        SnapshotBegin::Taken(pending) => pending,
        SnapshotBegin::Skipped(reason) => panic!("snapshot skipped: {reason:?}"),
    }
}
fn pre_run_manifest(vault: &Vault, id: &str, root: usize) -> String {
    let v = vault.lock().unwrap();
    v.record(&scope(), id)
        .unwrap()
        .snapshot
        .as_ref()
        .unwrap()
        .roots[root]
        .manifest
        .clone()
        .unwrap()
}
fn object_of(v: &LockedVault, manifest: &str, path: &str) -> ObjRef {
    v.read_manifest(&scope().namespace(), manifest)
        .unwrap()
        .files
        .iter()
        .find(|file| file.path == path)
        .and_then(|file| file.content.object().cloned())
        .unwrap()
}
fn readable(v: &LockedVault, object: &ObjRef) -> bool {
    v.read_object(&scope().namespace(), object).is_ok()
}

#[test]
fn a_run_without_changes_leaves_no_record_and_rebases_the_next_scan() {
    let (root_dir, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let daemon = daemon(root_dir.path());
    let tree = Tree::new();
    for index in 0..10 {
        let name = format!("file-{index}.txt");
        tree.write(&name, format!("content {index}\n").as_bytes());
        tree.age(&name);
    }
    // Within the racy window of the pre-run scan.
    tree.write("recent.txt", b"recent\n");
    let handles = [tree.handle()];
    let identities = ["root-1".to_owned()];
    let request = snapshot_request(
        &executor,
        "c",
        "op",
        roots(&handles, &identities),
        ScanLimits::default(),
    );
    let pending = taken(
        vault
            .begin_snapshot(request, |record, bytes| reserve(&daemon, record, bytes))
            .unwrap(),
    );
    let id = pending.record_id().to_owned();
    let pre_run = pre_run_manifest(&vault, &id, 0);
    assert!(daemon.lock().unwrap().reserved_bytes() > 0);
    let objects_before = objects(root_dir.path(), &scope());
    let (mut v, finished) = vault
        .finish_snapshot(pending, 2000, |record, bytes| {
            reserve(&daemon, record, bytes)
        })
        .unwrap();
    let SnapshotFinish::Unchanged {
        net: WorkspaceDelta::Unchanged,
        id: unchanged,
        started_at_ms,
        finished_at_ms,
    } = finished
    else {
        panic!("a run without changes kept its record");
    };
    assert_eq!((unchanged, started_at_ms, finished_at_ms), (id, 1000, 2000));
    assert!(v.list(&scope(), None).is_empty());
    let latest = pointer(&v, "c", "root-1").unwrap();
    assert_eq!(latest.sha256, pre_run);
    assert_eq!(latest.files, 11);
    // Nothing was published after the command.
    assert_eq!(objects(root_dir.path(), &scope()), objects_before);
    // Usage holds the objects and the pointer, no record.
    let namespace = scope().namespace();
    assert_eq!(
        v.usage_report().namespaces[&namespace],
        v.ledger.namespaces[&namespace].bytes + latest.serialized_bytes
    );
    settle(&daemon, &mut v, "c", "op");
    assert_eq!(daemon.lock().unwrap().reserved_bytes(), 0);
    assert_eq!(daemon.lock().unwrap().used_bytes(), v.used_bytes());
    drop(v);
    // The next scan starts from the pre-run manifest: aged files are not
    // reread, the racy file and the changed file are.
    tree.write("file-3.txt", b"changed 3\n");
    tree.age("file-3.txt");
    let start = reads();
    let pending = begin(&vault, &executor, &handles[0], "c", "next");
    assert_eq!(reads() - start, 2);
    tree.write("file-5.txt", b"changed 5\n");
    let (record, changes) = finish(&vault, pending);
    let record = record.unwrap();
    assert_eq!(record.change, ChangeState::Completed);
    assert_eq!(record.entry_count(), 1);
    assert_eq!(changes[0].path, "file-5.txt");
    let v = vault.lock().unwrap();
    let material = v
        .entry_material(&scope(), "c", &record.id, 0, 2001)
        .unwrap();
    assert_eq!(material.before.unwrap(), b"content 5\n");
}

#[test]
fn an_unconfirmed_pointer_reservation_keeps_the_previous_pointers() {
    let (root_dir, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let daemon = daemon(root_dir.path());
    let (tree_a, tree_b) = (Tree::new(), Tree::new());
    tree_a.write("a.txt", b"a 1\n");
    tree_a.age("a.txt");
    tree_b.write("b.txt", b"b 1\n");
    tree_b.age("b.txt");
    let handles = [tree_a.handle(), tree_b.handle()];
    let identities = ["root-1".to_owned(), "root-2".to_owned()];
    // A completed run gives root-1 a pointer.
    let pending = begin(&vault, &executor, &handles[0], "c", "first");
    tree_a.write("a.txt", b"a 2\n");
    tree_a.age("a.txt");
    finish(&vault, pending);
    let previous = pointer(&vault.lock().unwrap(), "c", "root-1").unwrap();
    for (operation, refusal) in [
        ("refused", io::ErrorKind::StorageFull),
        ("timed-out", io::ErrorKind::TimedOut),
    ] {
        // root-2 has no pointer yet, so the update needs ledger growth.
        let refuse = Cell::new(false);
        let reserve = |record: &Record, bytes: u64| {
            if refuse.get() {
                Err(io::Error::new(refusal, "quota"))
            } else {
                reserve(&daemon, record, bytes)
            }
        };
        let request = snapshot_request(
            &executor,
            "c",
            operation,
            roots(&handles, &identities),
            ScanLimits::default(),
        );
        let pending = taken(vault.begin_snapshot(request, reserve).unwrap());
        let id = pending.record_id().to_owned();
        refuse.set(true);
        let (mut v, finished) = vault.finish_snapshot(pending, 2000, reserve).unwrap();
        assert!(matches!(finished, SnapshotFinish::Unchanged { .. }));
        assert!(v.record(&scope(), &id).is_none());
        assert_eq!(pointer(&v, "c", "root-1").unwrap().sha256, previous.sha256);
        assert!(pointer(&v, "c", "root-2").is_none());
        settle(&daemon, &mut v, "c", operation);
        assert_eq!(daemon.lock().unwrap().reserved_bytes(), 0);
        drop(v);
        let reopened = Vault::open(root_dir.path()).unwrap().lock().unwrap();
        assert!(reopened.record(&scope(), &id).is_none());
        assert_eq!(
            pointer(&reopened, "c", "root-1").unwrap().sha256,
            previous.sha256
        );
    }
    // The next run reports its changes against the kept baseline.
    tree_a.write("a.txt", b"a 3\n");
    let pending = begin(&vault, &executor, &handles[0], "c", "third");
    tree_a.write("a.txt", b"a 4\n");
    let (record, changes) = finish(&vault, pending);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].kind, ChangeKind::Modified);
    let v = vault.lock().unwrap();
    let material = v
        .entry_material(&scope(), "c", &record.unwrap().id, 0, 2001)
        .unwrap();
    assert_eq!(material.before.unwrap(), b"a 3\n");
}

/// Add manifest pointers of other conversations until the persisted ledger
/// is `target` bytes, give or take a few.
fn fill_ledger(v: &mut LockedVault, target: usize) {
    let filler = |index: usize, length: usize| {
        let mut pointer = ManifestPointer {
            observed_at_ns: 0,
            scope: scope(),
            conversation: format!("{index:08}{}", "f".repeat(length)),
            directory_identity: "filler".into(),
            sha256: "0".repeat(64),
            files: 0,
            updated_at_ms: 1000,
            expires_at_ms: u64::MAX / 2,
            serialized_bytes: 0,
        };
        pointer.rebill().unwrap();
        pointer
    };
    let size = |v: &LockedVault| serde_json::to_vec(&v.ledger).unwrap().len();
    let empty = size(v);
    let one = filler(0, 0);
    v.ledger.manifests.insert(one.key(), one);
    let each = size(v) - empty;
    for index in 1..(target - empty) / each - 1 {
        let pointer = filler(index, 0);
        v.ledger.manifests.insert(pointer.key(), pointer);
    }
    let last = filler(usize::MAX / 2, target - size(v) - each);
    v.ledger.manifests.insert(last.key(), last);
    v.persist().unwrap();
}

#[test]
fn a_ledger_at_its_bound_keeps_the_previous_pointers() {
    let (root_dir, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let daemon = daemon(root_dir.path());
    let trees: Vec<Tree> = (0..8)
        .map(|index| {
            let tree = Tree::new();
            tree.write("f.txt", format!("root {index}\n").as_bytes());
            tree.age("f.txt");
            tree
        })
        .collect();
    let handles: Vec<File> = trees.iter().map(Tree::handle).collect();
    let identities: Vec<String> = (0..8).map(|index| format!("root-{index}")).collect();
    let pending = begin(&vault, &executor, &handles[0], "c", "first");
    trees[0].write("f.txt", b"root 0 changed\n");
    finish(&vault, pending);
    // `begin` names its root "root-1".
    let previous = pointer(&vault.lock().unwrap(), "c", "root-1").unwrap();
    let request = snapshot_request(
        &executor,
        "c",
        "op",
        roots(&handles, &identities),
        ScanLimits::default(),
    );
    let pending = taken(
        vault
            .begin_snapshot(request, |record, bytes| reserve(&daemon, record, bytes))
            .unwrap(),
    );
    let id = pending.record_id().to_owned();
    // Removing the record leaves room, but not for seven new pointers.
    fill_ledger(&mut vault.lock().unwrap(), MAX_LEDGER_BYTES as usize - 300);
    let (mut v, finished) = vault
        .finish_snapshot(pending, 2000, |record, bytes| {
            reserve(&daemon, record, bytes)
        })
        .unwrap();
    assert!(matches!(finished, SnapshotFinish::Unchanged { .. }));
    assert!(v.record(&scope(), &id).is_none());
    assert!(
        (0..8)
            .filter(|index| *index != 1)
            .all(|index| pointer(&v, "c", &format!("root-{index}")).is_none())
    );
    assert_eq!(pointer(&v, "c", "root-1").unwrap().sha256, previous.sha256);
    settle(&daemon, &mut v, "c", "op");
    assert_eq!(daemon.lock().unwrap().reserved_bytes(), 0);
    drop(v);
    let reopened = Vault::open(root_dir.path()).unwrap().lock().unwrap();
    assert!(reopened.record(&scope(), &id).is_none());
    assert_eq!(
        pointer(&reopened, "c", "root-1").unwrap().sha256,
        previous.sha256
    );
    assert!(reopened.ledger_bytes <= MAX_LEDGER_BYTES);
}

#[test]
fn an_unsettled_run_without_changes_is_cleared_by_reconciliation() {
    let (root_dir, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let daemon = daemon(root_dir.path());
    let tree = Tree::new();
    tree.write("a.txt", b"a\n");
    let handles = [tree.handle()];
    let identities = ["root-1".to_owned()];
    let request = snapshot_request(
        &executor,
        "c",
        "op",
        roots(&handles, &identities),
        ScanLimits::default(),
    );
    let pending = taken(
        vault
            .begin_snapshot(request, |record, bytes| reserve(&daemon, record, bytes))
            .unwrap(),
    );
    let (v, finished) = vault
        .finish_snapshot(pending, 2000, |record, bytes| {
            reserve(&daemon, record, bytes)
        })
        .unwrap();
    assert!(matches!(finished, SnapshotFinish::Unchanged { .. }));
    // The worker exits before settling.
    drop(v);
    assert!(daemon.lock().unwrap().reserved_bytes() > 0);
    let mut v = Vault::open(root_dir.path()).unwrap().lock().unwrap();
    v.recover_interrupted(3000).unwrap();
    v.reconcile("user-a", &mut daemon.lock().unwrap()).unwrap();
    assert_eq!(daemon.lock().unwrap().reserved_bytes(), 0);
    assert_eq!(daemon.lock().unwrap().used_bytes(), v.used_bytes());
}

/// Command A changes `x.txt`; `w.txt` then changes outside any command, so
/// the run without changes that follows stores `w.txt`'s new content, held
/// only by its pre-run manifest.
fn manifest_only_object(
    vault: &Vault,
    executor: &Executor,
    tree: &Tree,
    w: &[u8],
    refuse: bool,
) -> (Record, String, ObjRef) {
    tree.write("x.txt", b"x 1\n");
    tree.write("w.txt", b"w 1\n");
    let root = tree.handle();
    let pending = begin(vault, executor, &root, "c", "a");
    tree.write("x.txt", b"x 2\n");
    let a = finish(vault, pending).0.unwrap();
    tree.write("w.txt", w);
    let other = Tree::new();
    let handles = [root, other.handle()];
    // The second root needs a new pointer, which may be refused.
    let identities = ["root-1".to_owned(), "root-2".to_owned()];
    let reserve = |_: &Record, _: u64| {
        if refuse {
            Err(io::Error::new(io::ErrorKind::StorageFull, "quota"))
        } else {
            Ok(())
        }
    };
    let request = snapshot_request(
        executor,
        "c",
        "b",
        roots(&handles, &identities),
        ScanLimits::default(),
    );
    let pending = taken(vault.begin_snapshot(request, no_quota).unwrap());
    let pre_run = pre_run_manifest(vault, pending.record_id(), 0);
    let (v, finished) = vault.finish_snapshot(pending, 2000, reserve).unwrap();
    assert!(matches!(finished, SnapshotFinish::Unchanged { .. }));
    let object = object_of(&v, &pre_run, "w.txt");
    (a, pre_run, object)
}

#[test]
fn a_new_pointer_keeps_the_pre_run_material_until_its_last_reference_is_gone() {
    let (_root, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let tree = Tree::new();
    let (a, pre_run, w) = manifest_only_object(&vault, &executor, &tree, b"w 2\n", false);
    let mut v = vault.lock().unwrap();
    assert_eq!(pointer(&v, "c", "root-1").unwrap().sha256, pre_run);
    v.sweep(5000).unwrap();
    assert!(readable(&v, &ObjRef::full(pre_run.clone())));
    assert_eq!(v.read_object(&scope().namespace(), &w).unwrap(), b"w 2\n");
    assert_eq!(before_of(&v, &a), b"x 1\n");
    assert_eq!(
        v.restore_targets(&scope(), "c", &a.id, None, 5000)
            .unwrap()
            .len(),
        1
    );
    // Once the pointer expires nothing holds them.
    let expiry = pointer(&v, "c", "root-1").unwrap().expires_at_ms;
    v.cleanup(expiry).unwrap();
    assert!(pointer(&v, "c", "root-1").is_none());
    v.sweep(expiry).unwrap();
    assert!(!readable(&v, &ObjRef::full(pre_run)));
    assert!(!readable(&v, &w));
}

#[test]
fn kept_pointers_leave_the_pre_run_material_to_the_sweep() {
    let (_root, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let tree = Tree::new();
    let (a, pre_run, w) = manifest_only_object(&vault, &executor, &tree, b"w 2\n", true);
    let mut v = vault.lock().unwrap();
    let kept = pointer(&v, "c", "root-1").unwrap();
    assert_ne!(kept.sha256, pre_run);
    v.sweep(5000).unwrap();
    assert!(!readable(&v, &ObjRef::full(pre_run)));
    assert!(!readable(&v, &w));
    assert!(readable(&v, &ObjRef::full(kept.sha256)));
    assert_eq!(before_of(&v, &a), b"x 1\n");
    assert_eq!(
        v.restore_targets(&scope(), "c", &a.id, None, 5000)
            .unwrap()
            .len(),
        1
    );
}

/// Incompressible-enough text of `len` bytes.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|index| {
            if index % 80 == 79 {
                return b'\n';
            }
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            b'a' + (state % 26) as u8
        })
        .collect()
}

#[test]
fn a_text_backup_reuses_an_object_held_only_by_a_manifest() {
    let (root_dir, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let daemon = daemon(root_dir.path());
    let tree = Tree::new();
    let held = noise(1536 * 1024, 7);
    let (_, _, w) = manifest_only_object(&vault, &executor, &tree, &held, false);
    let mut v = vault.lock().unwrap();
    let namespace = scope().namespace();
    let stored = v.ledger.namespaces[&namespace].bytes;
    let frame = fs::metadata(namespace_dir(root_dir.path(), &scope()).join(&w.sha256))
        .unwrap()
        .len();
    // Room for the edit's delta and its record, not for storing `held` again.
    let max_bytes = v.used_bytes() + 64 * 1024;
    assert!(frame > 64 * 1024 && max_bytes >= 1024 * 1024);
    v.set_policy(Policy {
        retention_days: 7,
        max_bytes,
    })
    .unwrap();
    let mut edited = held.clone();
    edited[100..104].copy_from_slice(b"EDIT");
    let record = v
        .backup(
            request(
                "c",
                "edit",
                RecordKind::TextEdit,
                vec![entry("w.txt", Some(&held), Some(&edited))],
            ),
            0,
            |record, bytes| reserve(&daemon, record, bytes),
        )
        .unwrap();
    assert_eq!(record.inline_entry().unwrap().before.as_ref(), Some(&w));
    commit(&mut v, &record);
    assert_eq!(before_of(&v, &record), held);
    // Only the new frames were stored and billed.
    assert_eq!(
        v.ledger.namespaces[&namespace].bytes - stored,
        record.published_bytes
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
    assert_eq!(daemon.lock().unwrap().reserved_bytes(), 0);
    assert_eq!(daemon.lock().unwrap().used_bytes(), v.used_bytes());
}

#[test]
fn a_pointer_of_an_old_credential_domain_blocks_a_new_domains_cleanup_claim() {
    let (_root, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let tree = Tree::new();
    tree.write("a.txt", b"a\n");
    let root = tree.handle();
    let pending = begin(&vault, &executor, &root, "c", "op");
    assert!(finish(&vault, pending).0.is_none());
    let mut v = vault.lock().unwrap();
    assert!(v.list(&scope(), None).is_empty());
    let new = Scope {
        authority: "central-b".into(),
        ..scope()
    };
    assert!(v.has_foreign_conversation(&new, "c"));
    v.delete_conversation(&new, "c", 3000).unwrap();
    // The old domain's material is still there.
    assert!(pointer(&v, "c", "root-1").is_some());
    let used = v.used_bytes();
    v.delete_conversation(&scope(), "c", 3001).unwrap();
    assert!(v.used_bytes() < used);
    let report = v.usage_report();
    v.acknowledge_settlement(&report).unwrap();
    assert!(v.cleanup_complete(&scope(), "c"));
    assert!(!v.has_foreign_conversation(&new, "c"));
}

#[test]
fn runs_that_cannot_tell_their_outcome_keep_their_records() {
    let (_root, vault) = fixture();
    let executor = vault.start_executor().unwrap();
    let tree = Tree::new();
    tree.write("a.txt", b"a\n");
    let root = tree.handle();
    // The command never started.
    let pending = begin(&vault, &executor, &root, "c", "not-started");
    let id = pending.record_id().to_owned();
    let v = vault.abandon_snapshot(pending, false, 2000).unwrap();
    assert_eq!(
        v.record(&scope(), &id).unwrap().change,
        ChangeState::Aborted
    );
    drop(v);
    // The worker stopped while the command ran.
    let pending = begin(&vault, &executor, &root, "c", "stopped");
    let id = pending.record_id().to_owned();
    let v = vault.abandon_snapshot(pending, true, 2000).unwrap();
    assert_eq!(
        v.record(&scope(), &id).unwrap().change,
        ChangeState::OutcomeUnknown
    );
    drop(v);
    // The conversation was deleted while the command ran.
    let pending = begin(&vault, &executor, &root, "d", "deleted");
    vault
        .lock()
        .unwrap()
        .delete_conversation(&scope(), "d", 2000)
        .unwrap();
    let (_, finished) = vault.finish_snapshot(pending, 2001, no_quota).unwrap();
    assert!(matches!(finished, SnapshotFinish::Discarded));
    // The post-run scan fails.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let pending = begin(&vault, &executor, &root, "c", "unreadable");
    let id = pending.record_id().to_owned();
    fs::set_permissions(tree.dir.path(), fs::Permissions::from_mode(0o000)).unwrap();
    let finished = vault.finish_snapshot(pending, 2002, no_quota);
    fs::set_permissions(tree.dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(finished.is_err());
    let v = vault.lock().unwrap();
    assert_eq!(
        v.record(&scope(), &id).unwrap().change,
        ChangeState::OutcomeUnknown
    );
    assert!(
        v.export_chunk(&mut ExportCache::new(), &scope(), "c", &id, 0, 0, 2003)
            .is_ok()
    );
}
