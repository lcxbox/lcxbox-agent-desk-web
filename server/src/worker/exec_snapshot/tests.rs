// The file reference store is process-wide; each test holds its lock for the
// whole command, including the awaits of its single-threaded runtime.
#![allow(clippy::await_holding_lock)]
use super::*;
use crate::worker::agent::file_reference_store::{
    command_changes, file_store_test_lock, text_mutation::RecoveryContext,
};
use desk_agent_protocol::computer_use::FilePatchAction;
use desk_agent_protocol::exec::{
    CommandChangeRestoreOutcome, ExecSandboxMode, ExecShellKind, ExecSnapshotRoot,
};
use desk_agent_protocol::{AgentErrorKind, ExecOutput, RiskLevel};
use desk_file_recovery::{ChangeState, ScanLimits, Scope, Vault};
use desk_ipc_protocol::message::{ExecSpawnReport, FileRecoveryExecutionContext};
use std::path::Path;
use std::time::Duration;

struct Fixture {
    data: tempfile::TempDir,
    /// Below `/tmp`, outside the macOS user temporary directory that a
    /// sandboxed command may write.
    work: tempfile::TempDir,
    outside: tempfile::TempDir,
    snapshots: ExecSnapshots,
    /// The worker's sandbox, with the data directory as its private
    /// directory, as in a running worker.
    sandbox: Arc<ExecSandbox>,
}

fn scratch_in_tmp(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap()
}

impl Fixture {
    fn new() -> Self {
        Self::with(
            ScanLimits {
                max_duration: Duration::from_secs(30),
                ..ScanLimits::default()
            },
            |_| ProtectedRoots::default(),
        )
    }

    fn with(limits: ScanLimits, protected: impl FnOnce(&Path) -> ProtectedRoots) -> Self {
        let data = tempfile::tempdir().unwrap();
        let work = scratch_in_tmp("exec-snapshot-work");
        let outside = scratch_in_tmp("exec-snapshot-outside");
        let protected = protected(work.path());
        let enabled =
            vault::Enabled::for_test(data.path().to_path_buf(), protected.clone(), limits).unwrap();
        let sandbox = ExecSandbox::start(
            Some(data.path().to_path_buf()),
            protected,
            vec![data.path().to_path_buf()],
        );
        Self {
            data,
            work,
            outside,
            snapshots: ExecSnapshots(Availability::Enabled(Arc::new(enabled))),
            sandbox: Arc::new(sandbox),
        }
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.work.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.work.path().join(path)).ok()
    }

    fn scope() -> Scope {
        Scope {
            authority: "test".into(),
            device: "device".into(),
            owner: "owner".into(),
            os_user: crate::file_recovery_service::platform_user::current().unwrap(),
        }
    }

    fn context(&self, operation: &str) -> RecoveryContext {
        RecoveryContext {
            input_seq: None,
            _test_data: None,
            execution_epoch: 0,
            data_root: self.data.path().to_path_buf(),
            quota: None,
            scope: Self::scope(),
            conversation_id: "conversation".into(),
            operation_id: operation.into(),
            generation: operation.into(),
        }
    }

    fn sandboxed_plan(&self, script: &str) -> ExecPlan {
        ExecPlan {
            sandbox_mode: ExecSandboxMode::Sandboxed,
            ..self.plan(script, 10_000)
        }
    }

    fn plan(&self, script: &str, timeout_ms: u32) -> ExecPlan {
        let cwd = self.work.path().to_str().unwrap().to_owned();
        ExecPlan {
            desktop: None,
            exec_request_id: desk_agent_protocol::exec::ExecRequestId("exec".into()),
            execution_generation: format!("gen-{}", uuid::Uuid::new_v4()),
            program: "sh".into(),
            argv: vec!["-c".into(), script.into()],
            cwd: Some(cwd.clone()),
            io_mode: desk_agent_protocol::exec::ExecIoMode::NonInteractive,
            shell: ExecShellKind::Native,
            risk: RiskLevel::Low,
            execution_basis: desk_agent_protocol::exec::ExecExecutionBasis::Template,
            template_id: "test".into(),
            approval_id: desk_agent_protocol::exec::ApprovalId("approval".into()),
            authorization: Default::default(),
            fingerprint: "fp".into(),
            timeout_ms,
            max_stdout_bytes: 4096,
            max_stderr_bytes: 4096,
            containment: Default::default(),
            snapshot_roots: vec![ExecSnapshotRoot::Cwd { path: cwd }],
            sandbox_mode: desk_agent_protocol::exec::ExecSandboxMode::Unrestricted,
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        }
    }

    async fn run(
        &self,
        plan: &ExecPlan,
        cancel: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> ExecOutput {
        self.run_with(plan, Some(binding()), cancel).await.0
    }

    /// Run through the worker's snapshot and sandbox path; also returns the
    /// spawn report.
    async fn run_with(
        &self,
        plan: &ExecPlan,
        binding: Option<ExecFileRecoveryBinding>,
        cancel: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> (ExecOutput, ExecSpawnReport) {
        let report = Arc::new(std::sync::Mutex::new(None));
        let sink = Arc::clone(&report);
        let no_secrets = desk_agent_protocol::edge_exec::SecretValues::default();
        let outcome = self
            .snapshots
            .run(plan, binding, &self.sandbox, |started, launch| {
                crate::worker::exec::execute_plan_cancellable(
                    plan,
                    &no_secrets,
                    launch,
                    move |report| {
                        if matches!(report, ExecSpawnReport::Started { .. }) {
                            started.store(true, Ordering::Release);
                        }
                        *sink.lock().unwrap() = Some(report);
                    },
                    cancel,
                )
            })
            .await;
        let report = report.lock().unwrap().take().expect("a spawn report");
        match outcome {
            AgentOutcome::Ok(OperationOutput::Exec(output)) => (output, report),
            other => panic!("expected exec output, got {other:?}"),
        }
    }

    /// Run `plan` with released secret values the way the worker does: the
    /// command through the snapshot path, then the report scrubbed.
    async fn run_with_secrets(
        &self,
        plan: &ExecPlan,
        secrets: &desk_agent_protocol::edge_exec::SecretValues,
    ) -> ExecOutput {
        let mut outcome = self
            .snapshots
            .run(plan, Some(binding()), &self.sandbox, |started, launch| {
                crate::worker::exec::execute_plan_cancellable(
                    plan,
                    secrets,
                    launch,
                    move |report| {
                        if matches!(report, ExecSpawnReport::Started { .. }) {
                            started.store(true, Ordering::Release);
                        }
                    },
                    None,
                )
            })
            .await;
        crate::worker::exec_secrets::scrub_file_changes(&mut outcome, secrets);
        match outcome {
            AgentOutcome::Ok(OperationOutput::Exec(output)) => output,
            other => panic!("expected exec output, got {other:?}"),
        }
    }

    fn restore(
        &self,
        report: &ExecFileChanges,
        operation: &str,
    ) -> desk_agent_protocol::exec::RestoreChangesOutput {
        let (action, target) = restore_action(report);
        let output =
            command_changes::restore(&target, &action, &self.context(operation), || Ok(()))
                .unwrap();
        let FilePatchAction::RestoreChanges { entries, .. } = &action else {
            unreachable!()
        };
        output.validate_for(entries).unwrap();
        output
    }
}

fn binding() -> ExecFileRecoveryBinding {
    ExecFileRecoveryBinding {
        recovery: FileRecoveryExecutionContext {
            snapshot_input: None,
            execution_epoch: 0,
            os_user: crate::file_recovery_service::platform_user::current().unwrap(),
            authority: "test".into(),
            conversation_id: "conversation".into(),
        },
        device: "device".into(),
        owner: "owner".into(),
    }
}

fn restore_action(
    report: &ExecFileChanges,
) -> (
    FilePatchAction,
    desk_agent_protocol::computer_use::ObjectRef,
) {
    use desk_agent_protocol::exec::{RestoreAuthorizationSource, RestoreChangeEntry};
    let entries: Vec<_> = report
        .changes
        .iter()
        .filter(|change| change.protected)
        .map(|change| {
            let root = &report.roots[usize::from(change.root)];
            RestoreChangeEntry {
                recreation: change.recreation,
                root: root.root.clone(),
                authorization_source: match &root.root {
                    ExecSnapshotRoot::Cwd { .. } => RestoreAuthorizationSource::CommandPolicy,
                    ExecSnapshotRoot::Grant { .. } => RestoreAuthorizationSource::DirectoryGrant,
                },
                target: root.directory.clone(),
                rel_path: change.path.clone(),
                kind: change.kind,
                before_sha256: change.before_sha256.clone(),
                after_sha256: change.after_sha256.clone(),
                overwrite: None,
            }
        })
        .collect();
    let target = entries[0].target.clone();
    (
        FilePatchAction::RestoreChanges {
            recovery_id: report.recovery_id.clone().unwrap(),
            entries,
        },
        target,
    )
}

fn listed(report: &ExecFileChanges) -> Vec<(&str, ExecFileChangeKind, bool)> {
    report
        .changes
        .iter()
        .map(|change| (change.path.as_str(), change.kind, change.protected))
        .collect()
}

fn changes_of(output: &ExecOutput, plan: &ExecPlan) -> ExecFileChanges {
    output.validate_file_changes(&plan.snapshot_roots).unwrap();
    output.file_changes.clone().expect("a change report")
}

#[tokio::test]
async fn a_formatting_command_reports_added_modified_and_deleted_files() {
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("a.txt", "a 1\n");
    fixture.write("b.txt", "b 1\n");
    fixture.write("sub/dir/c.txt", "c 1\n");
    fixture.write("keep.txt", "keep\n");
    let plan = fixture.plan(
        "printf 'a 2\\n' > a.txt && rm b.txt && rm -r sub && printf 'd 2\\n' > d.txt",
        10_000,
    );
    let output = fixture.run(&plan, None).await;
    assert_eq!(output.exit_code, Some(0), "{output:?}");
    let report = changes_of(&output, &plan);
    assert_eq!(report.snapshot, ExecSnapshotOutcome::Taken);
    assert!(!report.truncated);
    assert_eq!(
        listed(&report),
        vec![
            ("a.txt", ExecFileChangeKind::Modified, true),
            ("b.txt", ExecFileChangeKind::Deleted, true),
            ("d.txt", ExecFileChangeKind::Added, true),
            ("sub/dir/c.txt", ExecFileChangeKind::Deleted, true),
        ]
    );
    // The working directory is reported with a durable reference a restore
    // can target, and the snapshot window covers the command.
    assert_eq!(report.roots[0].root, plan.snapshot_roots[0]);
    assert!(report.started_at_unix_ms <= report.finished_at_unix_ms);
}

#[tokio::test]
async fn excluded_and_ignored_paths_are_not_reported() {
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write(".gitignore", "*.log\n");
    fixture.write("app.log", "old\n");
    fixture.write("node_modules/pkg/index.js", "old\n");
    fixture.write("src/main.rs", "fn main() {}\n");
    let plan = fixture.plan(
        "printf 'new\\n' > app.log && printf 'new\\n' > node_modules/pkg/index.js \
         && printf '*.log\\n*.tmp\\n' > .gitignore && printf 'x\\n' > src/new.tmp",
        10_000,
    );
    let output = fixture.run(&plan, None).await;
    let report = changes_of(&output, &plan);
    // The rules are frozen before the run: the edited `.gitignore` is a
    // change itself, and the new `*.tmp` rule does not hide `src/new.tmp`.
    assert_eq!(
        listed(&report),
        vec![
            (".gitignore", ExecFileChangeKind::Modified, true),
            ("src/new.tmp", ExecFileChangeKind::Added, true),
        ]
    );
}

#[tokio::test]
async fn timed_out_and_cancelled_commands_still_get_the_final_scan() {
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("a.txt", "a 1\n");
    // The write must land before the timeout; leave room for a loaded host.
    let plan = fixture.plan("printf 'a 2\\n' > a.txt; sleep 20", 3_000);
    let output = fixture.run(&plan, None).await;
    assert_eq!(
        output.failure.as_ref().unwrap().kind,
        AgentErrorKind::Timeout
    );
    assert_eq!(
        listed(&changes_of(&output, &plan)),
        vec![("a.txt", ExecFileChangeKind::Modified, true)]
    );

    let plan = fixture.plan("printf 'a 3\\n' > a.txt; sleep 20", 30_000);
    let cancel = crate::worker::exec::ExecCancel::new();
    let stop = cancel.clone();
    // Cancel only once the command has written, however slowly it starts.
    let written = fixture.work.path().join("a.txt");
    let canceller = tokio::spawn(async move {
        while std::fs::read_to_string(&written).ok().as_deref() != Some("a 3\n") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop.cancel();
    });
    let output = fixture.run(&plan, Some(cancel.subscribe())).await;
    // A command that never wrote ends by its timeout and fails below.
    canceller.abort();
    assert_eq!(
        output.failure.as_ref().unwrap().kind,
        AgentErrorKind::Cancelled
    );
    assert_eq!(
        listed(&changes_of(&output, &plan)),
        vec![("a.txt", ExecFileChangeKind::Modified, true)]
    );
}

#[tokio::test]
async fn a_command_that_never_started_reports_nothing_and_aborts_its_snapshot() {
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("a.txt", "a 1\n");
    let mut plan = fixture.plan("", 10_000);
    plan.program = "lcxbox-definitely-not-a-real-binary".into();
    plan.argv.clear();
    let output = fixture.run(&plan, None).await;
    assert!(!output.started);
    assert_eq!(output.file_changes, None);
    let vault = Vault::open(fixture.data.path()).unwrap();
    let records = vault
        .lock()
        .unwrap()
        .list(&Fixture::scope(), Some("conversation"));
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].change, ChangeState::Aborted);
}

#[tokio::test]
async fn a_crashed_executor_leaves_an_unknown_outcome_that_cannot_be_restored() {
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("a.txt", "a 1\n");
    let plan = fixture.plan("true", 10_000);
    let Availability::Enabled(enabled) = &fixture.snapshots.0 else {
        unreachable!()
    };
    // The worker dies after the pre-run scan: neither finish nor abandon
    // runs, and its executor lock goes away with it.
    let pending = enabled.prepare(&plan, Some(binding()), None).unwrap();
    let recovery_id = pending.recovery_id().to_owned();
    drop(pending);
    let Fixture {
        data,
        work: _work,
        outside: _outside,
        snapshots,
        sandbox: _sandbox,
    } = fixture;
    drop(snapshots);
    let vault = Vault::open(data.path()).unwrap();
    let mut locked = vault.lock().unwrap();
    locked.recover_interrupted(now_ms()).unwrap();
    let scope = Fixture::scope();
    assert_eq!(
        locked.record(&scope, &recovery_id).unwrap().change,
        ChangeState::OutcomeUnknown
    );
    let refused = locked
        .restore_targets(&scope, "conversation", &recovery_id, None, now_ms())
        .unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
}

#[tokio::test]
async fn limits_and_protected_roots_skip_the_snapshot_but_not_the_command() {
    let _store = file_store_test_lock();
    let fixture = Fixture::with(
        ScanLimits {
            max_files: 1,
            max_duration: Duration::from_secs(10),
        },
        |_| ProtectedRoots::default(),
    );
    fixture.write("a.txt", "a\n");
    fixture.write("b.txt", "b\n");
    let plan = fixture.plan("printf 'c\\n' > c.txt", 10_000);
    let output = fixture.run(&plan, None).await;
    let report = changes_of(&output, &plan);
    assert_eq!(
        report.snapshot,
        ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::FileLimit)
    );
    assert_eq!(fixture.read("c.txt").as_deref(), Some("c\n"));

    // A root that holds product data is refused after canonicalization.
    let fixture = Fixture::with(ScanLimits::default(), |work| {
        ProtectedRoots::new(None, Vec::new(), [work.join("data")])
    });
    let plan = fixture.plan("printf 'c\\n' > c.txt", 10_000);
    let output = fixture.run(&plan, None).await;
    assert_eq!(
        changes_of(&output, &plan).snapshot,
        ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::ProtectedRoot)
    );
    assert_eq!(fixture.read("c.txt").as_deref(), Some("c\n"));
}

#[tokio::test]
async fn system_identity_and_root_pty_take_no_snapshot() {
    let fixture = Fixture::new();
    let snapshots = ExecSnapshots(Availability::SystemIdentity);
    let plan = fixture.plan("printf 'x\\n' > x.txt", 10_000);
    let no_secrets = desk_agent_protocol::edge_exec::SecretValues::default();
    let outcome = snapshots
        .run(&plan, Some(binding()), &fixture.sandbox, |_, launch| {
            crate::worker::exec::execute_plan_cancellable(&plan, &no_secrets, launch, |_| {}, None)
        })
        .await;
    let AgentOutcome::Ok(OperationOutput::Exec(output)) = outcome else {
        panic!("expected exec output")
    };
    assert_eq!(
        changes_of(&output, &plan).snapshot,
        ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::SystemIdentity)
    );
    assert_eq!(fixture.read("x.txt").as_deref(), Some("x\n"));

    let root_pty = root_pty_report(&plan, now_ms()).unwrap();
    root_pty.validate_for(&plan.snapshot_roots).unwrap();
    assert_eq!(
        root_pty.snapshot,
        ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::SystemIdentity)
    );
    let mut without_roots = plan;
    without_roots.snapshot_roots.clear();
    assert_eq!(root_pty_report(&without_roots, now_ms()), None);
}

#[tokio::test]
async fn a_plan_without_roots_or_binding_is_handled_without_storage() {
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    let mut plan = fixture.plan("true", 10_000);
    plan.snapshot_roots.clear();
    assert_eq!(fixture.run(&plan, None).await.file_changes, None);

    let plan = fixture.plan("true", 10_000);
    let (output, _) = fixture.run_with(&plan, None, None).await;
    assert_eq!(
        changes_of(&output, &plan).snapshot,
        ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::StorageUnavailable)
    );
}

#[tokio::test]
async fn restore_refuses_missing_parents_and_can_itself_be_undone() {
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("a.txt", "a 1\n");
    fixture.write("b.txt", "b 1\n");
    fixture.write("sub/dir/c.txt", "c 1\n");
    let plan = fixture.plan(
        "printf 'a 2\\n' > a.txt && rm b.txt && rm -r sub && printf 'd 2\\n' > d.txt",
        10_000,
    );
    let command = changes_of(&fixture.run(&plan, None).await, &plan);

    let restored = fixture.restore(&command, "restore-1");
    assert!(
        restored.results.iter().all(|result| result.outcome
            == if result.rel_path == "sub/dir/c.txt" {
                CommandChangeRestoreOutcome::Conflict
            } else {
                CommandChangeRestoreOutcome::Restored
            }),
        "{restored:?}"
    );
    // A conflict is a definitive outcome for the missing parent.
    assert!(restored.verified());
    assert_eq!(restored.results.len(), 4);
    assert_eq!(fixture.read("a.txt").as_deref(), Some("a 1\n"));
    assert_eq!(fixture.read("b.txt").as_deref(), Some("b 1\n"));
    assert_eq!(fixture.read("sub/dir/c.txt"), None);
    assert_eq!(fixture.read("d.txt"), None);
    assert_eq!(
        listed(&restored.file_changes),
        vec![
            ("a.txt", ExecFileChangeKind::Modified, true),
            ("b.txt", ExecFileChangeKind::Added, true),
            ("d.txt", ExecFileChangeKind::Deleted, true),
        ]
    );

    // Undo the restore: the command's result comes back.
    let undone = fixture.restore(&restored.file_changes, "restore-2");
    assert!(undone.verified());
    assert_eq!(fixture.read("a.txt").as_deref(), Some("a 2\n"));
    assert_eq!(fixture.read("b.txt"), None);
    assert_eq!(fixture.read("sub/dir/c.txt"), None);
    assert_eq!(fixture.read("d.txt").as_deref(), Some("d 2\n"));
}

#[tokio::test]
async fn restoring_two_roots_with_the_same_file_name_keeps_each_result_and_inverse_separate() {
    use crate::worker::agent::file_reference_store::issue;
    let _guard = file_store_test_lock();
    let fixture = Fixture::new();
    let other = fixture.outside.path().join("same.txt");
    fixture.write("same.txt", "first");
    std::fs::write(&other, b"second").unwrap();
    let command = format!(
        "printf new > same.txt && printf new > '{}'",
        other.display()
    );
    let mut plan = fixture.plan(&command, 10_000);
    plan.snapshot_roots.push(ExecSnapshotRoot::Grant {
        directory_request_id: "second-grant".into(),
        directory: issue(fixture.outside.path()).unwrap(),
    });
    let snapshot = changes_of(&fixture.run(&plan, None).await, &plan);
    assert_eq!(snapshot.changes.len(), 2);
    let restored = fixture.restore(&snapshot, "restore-roots");
    assert_eq!(restored.results.len(), 2);
    assert!(
        restored
            .results
            .iter()
            .all(|result| result.outcome == CommandChangeRestoreOutcome::Restored)
    );
    assert_eq!(fixture.read("same.txt").as_deref(), Some("first"));
    assert_eq!(std::fs::read(&other).unwrap(), b"second");
    fixture.write("same.txt", "external");
    let undo = fixture.restore(&restored.file_changes, "undo-roots");
    assert_eq!(
        undo.results[0].outcome,
        CommandChangeRestoreOutcome::Conflict
    );
    assert_eq!(
        undo.results[1].outcome,
        CommandChangeRestoreOutcome::Restored
    );
    assert_eq!(undo.file_changes.changes.len(), 1);
    assert_eq!(fixture.read("same.txt").as_deref(), Some("external"));
    assert_eq!(std::fs::read(other).unwrap(), b"new");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn restore_preserves_metadata_fence_under_linux_relatime() {
    let _guard = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("note.txt", "before");
    let plan = fixture.plan("printf after > note.txt", 10_000);
    let snapshot = changes_of(&fixture.run(&plan, None).await, &plan);
    assert_eq!(snapshot.changes.len(), 1);
    let file = std::fs::File::open(fixture.work.path().join("note.txt")).unwrap();
    let old_atime = std::time::UNIX_EPOCH + Duration::from_secs(1);
    file.set_times(std::fs::FileTimes::new().set_accessed(old_atime))
        .unwrap();
    drop(file);
    let restored = fixture.restore(&snapshot, "relatime-restore");
    assert_eq!(restored.results.len(), 1);
    assert!(
        restored
            .results
            .iter()
            .all(|result| result.outcome == CommandChangeRestoreOutcome::Restored),
        "{restored:?}"
    );
    assert_eq!(fixture.read("note.txt").as_deref(), Some("before"));
}

#[tokio::test]
async fn overwrite_binds_the_approved_object_and_backs_up_the_displaced_bytes() {
    use crate::worker::agent::file_reference_store::issue;
    use desk_agent_protocol::exec::RestoreOverwrite;
    use sha2::{Digest, Sha256};
    let _guard = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("notes.txt", "A");
    let mut plan = fixture.plan("rm notes.txt", 10_000);
    plan.snapshot_roots = vec![ExecSnapshotRoot::Grant {
        directory_request_id: "grant".into(),
        directory: issue(fixture.work.path()).unwrap(),
    }];
    let snapshot = changes_of(&fixture.run(&plan, None).await, &plan);
    let path = fixture.work.path().join("notes.txt");
    fixture.write("notes.txt", "B");
    let (mut action, root) = restore_action(&snapshot);
    let FilePatchAction::RestoreChanges { entries, .. } = &mut action else {
        unreachable!()
    };
    entries[0].overwrite = Some(RestoreOverwrite {
        file: issue(&path).unwrap(),
        read_call_id: "read-B".into(),
        sha256: format!("{:x}", Sha256::digest(b"B")),
    });
    std::fs::rename(&path, fixture.work.path().join("old-B")).unwrap();
    fixture.write("notes.txt", "B");
    let conflict =
        command_changes::restore(&root, &action, &fixture.context("stale"), || Ok(())).unwrap();
    assert_eq!(
        conflict.results[0].outcome,
        CommandChangeRestoreOutcome::Conflict
    );
    assert!(conflict.file_changes.recovery_id.is_none());
    assert_eq!(fixture.read("notes.txt").as_deref(), Some("B"));
    let FilePatchAction::RestoreChanges { entries, .. } = &mut action else {
        unreachable!()
    };
    entries[0].overwrite.as_mut().unwrap().file = issue(&path).unwrap();
    let restored =
        command_changes::restore(&root, &action, &fixture.context("fresh"), || Ok(())).unwrap();
    let FilePatchAction::RestoreChanges { entries, .. } = &action else {
        unreachable!()
    };
    restored.validate_for(entries).unwrap();
    assert_eq!(fixture.read("notes.txt").as_deref(), Some("A"));
    let undo = fixture.restore(&restored.file_changes, "undo-B");
    assert_eq!(
        undo.results[0].outcome,
        CommandChangeRestoreOutcome::Restored
    );
    assert_eq!(fixture.read("notes.txt").as_deref(), Some("B"));
}

#[tokio::test]
async fn restore_skips_files_changed_after_the_command_as_conflicts() {
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("a.txt", "a 1\n");
    fixture.write("b.txt", "b 1\n");
    let plan = fixture.plan("printf 'a 2\\n' > a.txt && printf 'b 2\\n' > b.txt", 10_000);
    let command = changes_of(&fixture.run(&plan, None).await, &plan);
    fixture.write("b.txt", "edited by the user\n");

    let restored = fixture.restore(&command, "restore-1");
    let outcomes: Vec<_> = restored
        .results
        .iter()
        .map(|result| (result.rel_path.as_str(), result.outcome))
        .collect();
    assert_eq!(
        outcomes,
        vec![
            ("a.txt", CommandChangeRestoreOutcome::Restored),
            ("b.txt", CommandChangeRestoreOutcome::Conflict),
        ]
    );
    assert_eq!(fixture.read("a.txt").as_deref(), Some("a 1\n"));
    assert_eq!(
        fixture.read("b.txt").as_deref(),
        Some("edited by the user\n")
    );
    assert_eq!(
        listed(&restored.file_changes),
        vec![("a.txt", ExecFileChangeKind::Modified, true)]
    );

    // Nothing left to restore: every file conflicts, no record is written.
    let again = fixture.restore(&command, "restore-2");
    assert_eq!(
        again.file_changes.snapshot,
        ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::StorageUnavailable)
    );
    assert!(
        again
            .results
            .iter()
            .all(|result| result.outcome == CommandChangeRestoreOutcome::Conflict)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn restore_never_writes_through_a_link_planted_in_the_path() {
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    fixture.write("sub/c.txt", "c 1\n");
    let plan = fixture.plan("rm -r sub", 10_000);
    let command = changes_of(&fixture.run(&plan, None).await, &plan);
    std::os::unix::fs::symlink(outside.path(), fixture.work.path().join("sub")).unwrap();

    let restored = fixture.restore(&command, "restore-1");
    assert_ne!(
        restored.results[0].outcome,
        CommandChangeRestoreOutcome::Restored
    );
    assert!(!outside.path().join("c.txt").exists());
}

#[test]
fn the_report_is_bounded_and_marks_truncation() {
    let roots = vec![ExecFileChangeRoot {
        root: ExecSnapshotRoot::Cwd {
            path: "/work".into(),
        },
        directory: desk_agent_protocol::computer_use::ObjectRef {
            token: "token".into(),
            snapshot_id: "snapshot".into(),
            object_kind: desk_agent_protocol::computer_use::ObjectKind::Directory,
        },
    }];
    let sha = "a".repeat(64);
    let change = |index: u64, path: String| desk_file_recovery::FileChange {
        attributes: None,
        index,
        root: 0,
        path,
        kind: desk_file_recovery::ChangeKind::Added,
        before_sha256: None,
        after_sha256: Some(sha.clone()),
        size: 1,
        protected: true,
    };
    let many: Vec<_> = (0..5_000)
        .map(|index| change(index, format!("src/generated/module_{index:05}.rs")))
        .collect();
    let report = taken("b".repeat(64), 1, 2, roots.clone(), many);
    assert!(report.truncated);
    assert!(!report.changes.is_empty());
    assert!(serde_json::to_vec(&report).unwrap().len() <= MAX_EXEC_FILE_CHANGES_BYTES);
    report.validate_for(&[roots[0].root.clone()]).unwrap();

    // A path the protocol cannot carry is dropped, never sent.
    let report = taken(
        "b".repeat(64),
        1,
        2,
        roots.clone(),
        vec![change(0, "ok.txt".into()), change(1, "bad\\name".into())],
    );
    assert!(report.truncated);
    assert_eq!(report.changes.len(), 1);
    report.validate_for(&[roots[0].root.clone()]).unwrap();

    let report = taken(
        "b".repeat(64),
        1,
        2,
        roots.clone(),
        vec![change(0, "ok.txt".into())],
    );
    assert!(!report.truncated);
}

/// Whether this host can run the command sandbox; Linux CI kernels below
/// Landlock ABI 3 and root runners skip the sandbox behaviour tests.
fn sandbox_available() -> bool {
    use desk_agent_protocol::exec::ExecSandboxSupport;
    match crate::worker::exec_sandbox::sandbox_support() {
        ExecSandboxSupport::Supported => true,
        other => {
            assert!(
                !cfg!(target_os = "macos") || unsafe { libc::geteuid() } == 0,
                "sandbox-exec must work on macOS: {other:?}"
            );
            eprintln!("command sandbox unavailable here, skipping: {other:?}");
            false
        }
    }
}

fn stdout_of(output: &ExecOutput) -> &str {
    match &output.streams {
        desk_agent_protocol::ExecOutputStreams::Split { stdout, .. } => stdout,
        other => panic!("expected split streams, got {other:?}"),
    }
}

fn assert_refused(output: &ExecOutput, report: &ExecSpawnReport, needle: &str) {
    assert!(!output.started, "{output:?}");
    assert_eq!(output.file_changes, None);
    let failure = output.failure.as_ref().expect("a refusal");
    assert_eq!(failure.kind, AgentErrorKind::UnsupportedCapability);
    assert!(failure.message.contains(needle), "{failure:?}");
    assert!(
        matches!(report, ExecSpawnReport::Failed { reason } if reason.contains(needle)),
        "{report:?}"
    );
}

#[tokio::test]
async fn a_sandboxed_command_writes_its_root_and_temp_only_and_is_snapshotted() {
    if !sandbox_available() {
        return;
    }
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("a.txt", "a 1\n");
    let outside = fixture.outside.path().join("escape.txt");
    let script = format!(
        "printf 'a 2\\n' > a.txt && printf 'n\\n' > new.txt && \
         (printf x > '{}' 2>/dev/null && echo escaped || echo denied) && \
         printf t > \"$TMPDIR/t\" && echo \"tmp=$TMPDIR\"",
        outside.display()
    );
    let plan = fixture.sandboxed_plan(&script);
    let (output, report) = fixture.run_with(&plan, Some(binding()), None).await;
    assert!(matches!(report, ExecSpawnReport::Started { .. }));
    assert_eq!(output.exit_code, Some(0), "{output:?}");
    let stdout = stdout_of(&output);
    assert!(
        stdout.contains("denied") && !stdout.contains("escaped"),
        "{stdout}"
    );
    assert!(!outside.exists(), "a write outside the root must fail");
    assert_eq!(fixture.read("a.txt").as_deref(), Some("a 2\n"));
    assert_eq!(fixture.read("new.txt").as_deref(), Some("n\n"));

    // The temporary directory is private to this execution, below the
    // worker's data directory, and removed afterwards.
    let temp = stdout
        .lines()
        .find_map(|line| line.strip_prefix("tmp="))
        .map(std::path::PathBuf::from)
        .expect("TMPDIR is set");
    let private = std::fs::canonicalize(fixture.data.path()).unwrap();
    assert!(temp.starts_with(private.join("exec-tmp")), "{temp:?}");
    assert!(!temp.exists(), "the temporary directory is removed");

    // The snapshot covers exactly the write root.
    let changes = changes_of(&output, &plan);
    assert_eq!(changes.snapshot, ExecSnapshotOutcome::Taken);
    assert_eq!(changes.roots.len(), 1);
    assert_eq!(changes.roots[0].root, plan.snapshot_roots[0]);
    assert_eq!(
        listed(&changes),
        vec![
            ("a.txt", ExecFileChangeKind::Modified, true),
            ("new.txt", ExecFileChangeKind::Added, true),
        ]
    );
}

#[tokio::test]
async fn a_snapshot_problem_does_not_lift_the_sandbox() {
    if !sandbox_available() {
        return;
    }
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    let outside = fixture.outside.path().join("escape.txt");
    let plan = fixture.sandboxed_plan(&format!(
        "printf 'n\\n' > new.txt; printf x > '{}'",
        outside.display()
    ));
    // Without a recovery binding the snapshot is skipped; the command still
    // runs in the sandbox.
    let (output, _) = fixture.run_with(&plan, None, None).await;
    assert!(output.started);
    assert_ne!(output.exit_code, Some(0), "{output:?}");
    assert!(!outside.exists());
    assert_eq!(fixture.read("new.txt").as_deref(), Some("n\n"));
    assert_eq!(
        changes_of(&output, &plan).snapshot,
        ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::StorageUnavailable)
    );
}

#[tokio::test]
async fn forbidden_or_unopenable_write_roots_refuse_the_command() {
    if !sandbox_available() {
        return;
    }
    let _store = file_store_test_lock();
    // A write root holding product data.
    let fixture = Fixture::with(ScanLimits::default(), |work| {
        ProtectedRoots::new(None, Vec::new(), [work.join("data")])
    });
    let plan = fixture.sandboxed_plan("printf 'c\\n' > c.txt");
    let (output, report) = fixture.run_with(&plan, Some(binding()), None).await;
    assert_refused(&output, &report, "cannot be a writable directory");
    assert_eq!(fixture.read("c.txt"), None);

    // A working directory that does not exist.
    let fixture = Fixture::new();
    let mut plan = fixture.sandboxed_plan("printf 'c\\n' > c.txt");
    let missing = fixture.work.path().join("missing");
    plan.cwd = Some(missing.to_str().unwrap().to_owned());
    plan.snapshot_roots = vec![ExecSnapshotRoot::Cwd {
        path: missing.to_str().unwrap().to_owned(),
    }];
    let (output, report) = fixture.run_with(&plan, Some(binding()), None).await;
    assert_refused(&output, &report, "write root is unavailable");

    // A granted directory replaced after it was granted.
    let fixture = Fixture::new();
    let granted = fixture.work.path().join("granted");
    std::fs::create_dir(&granted).unwrap();
    let reference = crate::worker::agent::file_reference_store::issue(&granted).unwrap();
    std::fs::rename(&granted, fixture.work.path().join("moved")).unwrap();
    std::fs::create_dir(&granted).unwrap();
    let mut plan = fixture.sandboxed_plan("printf 'c\\n' > granted/c.txt");
    plan.snapshot_roots = vec![ExecSnapshotRoot::Grant {
        directory_request_id: "grant".into(),
        directory: reference,
    }];
    let (output, report) = fixture.run_with(&plan, Some(binding()), None).await;
    assert_refused(&output, &report, "write root is unavailable");
    assert!(!granted.join("c.txt").exists());
}

#[tokio::test]
async fn a_worker_without_sandbox_support_refuses_sandboxed_plans() {
    let _store = file_store_test_lock();
    let mut fixture = Fixture::new();
    fixture.sandbox = Arc::new(ExecSandbox::start(
        None,
        ProtectedRoots::default(),
        Vec::new(),
    ));
    let plan = fixture.sandboxed_plan("printf 'c\\n' > c.txt");
    let (output, report) = fixture.run_with(&plan, Some(binding()), None).await;
    assert_refused(&output, &report, "cannot sandbox commands");
    assert_eq!(fixture.read("c.txt"), None);

    // An unrestricted plan on the same worker runs as before.
    let plan = fixture.plan("printf 'c\\n' > c.txt", 10_000);
    let output = fixture.run(&plan, None).await;
    assert_eq!(output.exit_code, Some(0), "{output:?}");
    assert_eq!(fixture.read("c.txt").as_deref(), Some("c\n"));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_setuid_program_refused_in_the_sandbox_carries_the_hint() {
    if !sandbox_available() {
        return;
    }
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    let mut plan = fixture.sandboxed_plan("/bin/ps -p $$");
    plan.snapshot_roots.clear();
    let (output, _) = fixture.run_with(&plan, Some(binding()), None).await;
    assert_eq!(output.exit_code, Some(126), "{output:?}");
    assert!(
        output
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.domain == "exec_sandbox"
                && diagnostic.message.contains("sandbox=false")),
        "{output:?}"
    );

    // The same failure outside the sandbox carries no hint.
    let mut plan = fixture.plan("exit 126", 10_000);
    plan.snapshot_roots.clear();
    let output = fixture.run(&plan, None).await;
    assert!(
        output
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.domain != "exec_sandbox")
    );
}

/// On macOS a sandboxed command cannot read the content of this product's
/// configuration and data directories (credentials such as the
/// `config.toml` tokens), while its own temporary directory below the
/// worker's data directory stays usable. The real worker passes every
/// default configuration directory.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn product_configuration_and_data_are_unreadable_in_the_sandbox() {
    if !sandbox_available() {
        return;
    }
    let defaults = crate::worker::exec_sandbox::read_protected_directories(Vec::new());
    let user = desk_utils::host_data_paths::HostDataPaths::resolve(
        desk_utils::host_data_paths::HostDataScope::User,
        None,
    )
    .unwrap();
    assert!(defaults.contains(&user.config_file().parent().unwrap().to_path_buf()));
    assert!(defaults.contains(&user.data_root().to_path_buf()));

    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    let secret = fixture.data.path().join("config.toml");
    std::fs::write(&secret, "tauri_ipc_token = \"secret\"\n").unwrap();
    let mut plan = fixture.sandboxed_plan(&format!(
        "(cat '{}' 2>/dev/null && echo leaked || echo unreadable) && \
         printf t > \"$TMPDIR/t\" && cat \"$TMPDIR/t\"",
        secret.display()
    ));
    plan.snapshot_roots.clear();
    let output = fixture.run(&plan, None).await;
    let stdout = stdout_of(&output);
    assert_eq!(output.exit_code, Some(0), "{output:?}");
    assert!(stdout.contains("unreadable"), "{stdout}");
    assert!(
        !stdout.contains("secret") && !stdout.contains("leaked"),
        "{stdout}"
    );
    assert!(stdout.ends_with('t') || stdout.ends_with("t\n"), "{stdout}");
}

fn secret_values(value: &str) -> desk_agent_protocol::edge_exec::SecretValues {
    desk_agent_protocol::edge_exec::SecretValues(
        [("abcdefghijklmnop".to_owned(), value.to_owned())]
            .into_iter()
            .collect(),
    )
}

/// A command without output creates a file named after the secret: the
/// change is left out and the report says it is incomplete, while the other
/// change stays.
#[tokio::test]
async fn a_file_named_after_a_secret_is_left_out_of_the_change_report() {
    let _lock = file_store_test_lock();
    let fixture = Fixture::new();
    let plan = ExecPlan {
        shell: ExecShellKind::Sh,
        ..fixture.plan("touch \"<secret:abcdefghijklmnop>.txt\" plain.txt", 10_000)
    };
    let output = fixture
        .run_with_secrets(&plan, &secret_values("synthetic-secret-name"))
        .await;
    assert!(output.failure.is_none(), "{output:?}");
    assert!(fixture.read("synthetic-secret-name.txt").is_some());
    match &output.streams {
        desk_agent_protocol::ExecOutputStreams::Split { stdout, .. } => assert!(stdout.is_empty()),
        other => panic!("unexpected streams {other:?}"),
    }
    let report = output.file_changes.expect("a change report");
    assert_eq!(report.snapshot, ExecSnapshotOutcome::Taken);
    assert!(report.truncated);
    let paths: Vec<_> = report.changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["plain.txt"]);
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("synthetic-secret-name")
    );
}

/// A working directory whose path holds the value takes the whole report
/// with it: the report's roots must equal the sealed roots, so they cannot
/// be rewritten.
#[tokio::test]
async fn a_working_directory_naming_a_secret_omits_the_change_report() {
    let _lock = file_store_test_lock();
    let fixture = Fixture::new();
    let directory = fixture
        .work
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let plan = ExecPlan {
        shell: ExecShellKind::Sh,
        ..fixture.plan("touch \"<secret:abcdefghijklmnop>-copy\"", 10_000)
    };
    let output = fixture
        .run_with_secrets(&plan, &secret_values(&directory))
        .await;
    assert!(output.failure.is_none(), "{output:?}");
    assert!(fixture.read(&format!("{directory}-copy")).is_some());
    assert!(output.file_changes.is_none());
}

/// The Unix write sandbox launches through its own command builder; the
/// value still reaches the script through the environment.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn a_sandboxed_command_receives_the_secret_value() {
    let _lock = file_store_test_lock();
    let fixture = Fixture::new();
    let plan = ExecPlan {
        shell: ExecShellKind::Sh,
        ..fixture.sandboxed_plan("printf '%s' \"<secret:abcdefghijklmnop>\" > value.txt")
    };
    let output = fixture
        .run_with_secrets(&plan, &secret_values("sandboxed \"value\" $(id)"))
        .await;
    assert!(output.failure.is_none(), "{output:?}");
    assert_eq!(
        fixture.read("value.txt").as_deref(),
        Some("sandboxed \"value\" $(id)")
    );
}

/// A command that changed nothing keeps its report, but the device keeps no
/// backup record for it: it is not listed, and a restore naming it changes
/// nothing.
#[tokio::test]
async fn an_unchanged_command_keeps_no_backup_record() {
    let _lock = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("a.txt", "a 1\n");
    let plan = fixture.plan("true", 10_000);
    let output = fixture.run(&plan, None).await;
    let unchanged = changes_of(&output, &plan);
    assert_eq!(unchanged.snapshot, ExecSnapshotOutcome::Taken);
    assert!(unchanged.changes.is_empty() && !unchanged.truncated);
    let unchanged_id = unchanged.recovery_id.clone().expect("a recovery id");
    let vault = Vault::open(fixture.data.path()).unwrap();
    assert!(
        vault
            .lock()
            .unwrap()
            .list(&Fixture::scope(), None)
            .iter()
            .all(|record| record.id != unchanged_id)
    );
    // A real change is kept; its restore aimed at the unchanged id fails.
    let changed = fixture.plan("printf 'a 2\\n' > a.txt", 10_000);
    let report = changes_of(&fixture.run(&changed, None).await, &changed);
    let record = report.recovery_id.clone().unwrap();
    assert!(
        vault
            .lock()
            .unwrap()
            .list(&Fixture::scope(), None)
            .iter()
            .any(|kept| kept.id == record)
    );
    let (mut action, target) = restore_action(&report);
    let FilePatchAction::RestoreChanges { recovery_id, .. } = &mut action else {
        unreachable!()
    };
    *recovery_id = unchanged_id;
    assert!(
        command_changes::restore(&target, &action, &fixture.context("restore"), || Ok(())).is_err()
    );
    assert_eq!(fixture.read("a.txt").as_deref(), Some("a 2\n"));
}

/// The record shows the command as planned, with the secret placeholder and
/// not its value, and each root's device path: the canonical working
/// directory and the granted directory's registered path. The file the
/// command wrote holds the value, and its diff shows it.
#[tokio::test]
async fn a_snapshot_record_shows_the_planned_command_and_its_root_paths() {
    let _lock = file_store_test_lock();
    let fixture = Fixture::new();
    let granted =
        crate::worker::agent::file_reference_store::issue(fixture.outside.path()).unwrap();
    let granted_path = command_changes::open_reference(&granted).unwrap().path;
    let script = "printf '%s' \"<secret:abcdefghijklmnop>\" > value.txt";
    let mut plan = ExecPlan {
        shell: ExecShellKind::Sh,
        ..fixture.plan(script, 10_000)
    };
    plan.snapshot_roots.push(ExecSnapshotRoot::Grant {
        directory_request_id: "grant".into(),
        directory: granted,
    });
    let output = fixture
        .run_with_secrets(&plan, &secret_values("synthetic-secret-value"))
        .await;
    assert!(output.failure.is_none(), "{output:?}");
    let report = output.file_changes.expect("a change report");
    let id = report.recovery_id.unwrap();
    let vault = Vault::open(fixture.data.path()).unwrap();
    let locked = vault.lock().unwrap();
    let scope = Fixture::scope();
    let record = locked.record(&scope, &id).unwrap();
    assert_eq!(record.command.as_deref(), Some(script));
    let page = locked
        .query_entries(&scope, "conversation", &id, 0, now_ms())
        .unwrap();
    let work = std::fs::canonicalize(fixture.work.path()).unwrap();
    assert_eq!(
        page.root_paths,
        [
            Some(work.to_str().unwrap().to_owned()),
            Some(granted_path.to_str().unwrap().to_owned())
        ]
    );
    let versions = locked
        .entry_versions(&scope, "conversation", &id, 0, now_ms())
        .unwrap();
    assert_eq!(versions.rel_path, "value.txt");
    assert_eq!(versions.after.as_deref(), Some("synthetic-secret-value"));
}

#[test]
fn the_command_display_is_the_script_or_the_quoted_argv_within_its_bound() {
    let fixture = Fixture::new();
    let shell = |shell, argv: &[&str]| ExecPlan {
        shell,
        program: "bash".into(),
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        ..fixture.plan("unused", 1)
    };
    for kind in [
        ExecShellKind::Bash,
        ExecShellKind::Sh,
        ExecShellKind::Powershell,
    ] {
        assert_eq!(
            command_display(&shell(kind, &["-lc", "echo \"<secret:REF>\" > out"])),
            "echo \"<secret:REF>\" > out"
        );
    }
    let native = ExecPlan {
        program: "git".into(),
        argv: vec![
            "commit".into(),
            "-m".into(),
            "two words".into(),
            "say \"hi\"".into(),
            String::new(),
        ],
        ..shell(ExecShellKind::Native, &[])
    };
    assert_eq!(
        command_display(&native),
        "git commit -m \"two words\" \"say \\\"hi\\\"\" \"\""
    );
    // Cut at a character boundary, ellipsis included.
    let long = "é".repeat(1000);
    let shown = command_display(&shell(ExecShellKind::Bash, &["-c", &long]));
    assert!(shown.len() <= desk_file_recovery::MAX_COMMAND_BYTES);
    assert!(shown.len() > desk_file_recovery::MAX_COMMAND_BYTES - 4);
    assert!(shown.ends_with('…') && shown.starts_with("éé"));
    let exact = "x".repeat(desk_file_recovery::MAX_COMMAND_BYTES);
    assert_eq!(
        command_display(&shell(ExecShellKind::Sh, &["-c", &exact])),
        exact
    );
}

#[test]
fn root_display_paths_drop_long_or_control_character_paths() {
    assert_eq!(
        root_display_path(Path::new("/srv/project")).as_deref(),
        Some("/srv/project")
    );
    assert_eq!(root_display_path(Path::new("/srv/a\u{1}b")), None);
    let longest = format!(
        "/{}",
        "d".repeat(desk_file_recovery::MAX_ROOT_PATH_BYTES - 1)
    );
    assert!(root_display_path(Path::new(&longest)).is_some());
    assert_eq!(root_display_path(Path::new(&format!("{longest}d"))), None);
}

#[tokio::test]
async fn single_grant_sets_working_directory_without_storage_or_explicit_cwd() {
    let _guard = file_store_test_lock();
    let fixture = Fixture::new();
    let mut plan = fixture.plan("pwd -P", 10_000);
    plan.cwd = None;
    plan.snapshot_roots = vec![ExecSnapshotRoot::Grant {
        directory_request_id: "approved".into(),
        directory: crate::worker::agent::file_reference_store::issue(fixture.work.path()).unwrap(),
    }];
    for mode in [ExecSandboxMode::Unrestricted, ExecSandboxMode::Sandboxed] {
        plan.sandbox_mode = mode;
        let (result, _) = fixture.run_with(&plan, None, None).await;
        assert!(result.succeeded(), "{result:?}");
        let desk_agent_protocol::ExecOutputStreams::Split { stdout, .. } = result.streams else {
            panic!()
        };
        assert_eq!(
            std::path::Path::new(stdout.trim()),
            fixture.work.path().canonicalize().unwrap()
        );
        assert!(plan.cwd.is_none());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn restore_keeps_tightened_permissions_and_recreates_private_executable() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = file_store_test_lock();
    let fixture = Fixture::new();
    for name in ["current", "script"] {
        fixture.write(name, "original");
        std::fs::set_permissions(
            fixture.work.path().join(name),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    let plan = fixture.plan(
        "printf changed > current && chmod 600 current && rm script",
        10_000,
    );
    let report = changes_of(&fixture.run(&plan, None).await, &plan);
    let script = report
        .changes
        .iter()
        .find(|entry| entry.path == "script")
        .unwrap();
    assert_eq!(
        script.recreation,
        Some(desk_agent_protocol::exec::Recreation::Executable)
    );
    let mut stale = report.clone();
    stale.changes.retain(|entry| entry.path == "script");
    stale.changes[0].recreation = Some(desk_agent_protocol::exec::Recreation::BasicPermissions);
    let refused = fixture.restore(&stale, "restore-wrong-mode");
    assert_eq!(
        refused.results[0].outcome,
        CommandChangeRestoreOutcome::Conflict
    );
    assert!(fixture.read("script").is_none());
    let restored = fixture.restore(&report, "restore-modes");
    assert!(restored.verified(), "{restored:?}");
    for (name, mode) in [("current", 0o600), ("script", 0o700)] {
        assert_eq!(fixture.read(name).as_deref(), Some("original"));
        assert_eq!(
            std::fs::metadata(fixture.work.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            mode
        );
    }
}

#[tokio::test]
async fn input_keeps_the_first_version_across_commands_and_rejects_late_starts() {
    use desk_agent_protocol::exec::{InputSnapshotStatus as Status, WorkspaceDelta};
    let _store = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("a.txt", "original");
    let mut auth = binding();
    auth.recovery.snapshot_input = Some(desk_agent_protocol::authz::SnapshotInput {
        seq: 1,
        operations: vec!["one".into()],
    });
    let Availability::Enabled(owner) = &fixture.snapshots.0 else {
        unreachable!()
    };
    let status = |seal| {
        owner
            .status(&Fixture::scope(), "conversation", 0, 1, "one", seal)
            .unwrap()
    };

    for index in 0..23 {
        let script = if index == 22 {
            "printf final > a.txt"
        } else {
            "printf intermediate > a.txt"
        };
        let mut plan = fixture.plan(script, 10000);
        if index == 0 {
            plan.cwd = None;
            plan.snapshot_roots = vec![ExecSnapshotRoot::Grant {
                directory_request_id: "root".into(),
                directory: crate::worker::agent::file_reference_store::issue(fixture.work.path())
                    .unwrap(),
            }];
        } else {
            auth.recovery.snapshot_input.as_mut().unwrap().operations = vec!["explicit".into()];
        }
        let (output, _) = fixture.run_with(&plan, Some(auth.clone()), None).await;
        assert!(output.succeeded(), "{output:?}");
        assert!(output.file_changes.is_none());
        assert_eq!(status(false), Status::Pending);
    }
    {
        let vault = Vault::open(fixture.data.path()).unwrap();
        let v = vault.lock().unwrap();
        let record = v
            .operation_record(&Fixture::scope(), "conversation", "one")
            .unwrap()
            .unwrap();
        assert_eq!(record.participation().unwrap().exited.len(), 23);
        assert!(
            v.operation_record(&Fixture::scope(), "conversation", "explicit")
                .unwrap()
                .is_none()
        );
    }
    let settled = status(true);
    assert_eq!(settled, status(false));
    assert_eq!(
        owner
            .status(&Fixture::scope(), "conversation", 0, 1, "explicit", true)
            .unwrap(),
        Status::Abandoned
    );
    let restarted = vault::Enabled::for_test(
        fixture.data.path().to_path_buf(),
        ProtectedRoots::default(),
        ScanLimits::default(),
    )
    .unwrap();
    assert_eq!(
        settled,
        restarted
            .status(&Fixture::scope(), "conversation", 0, 1, "one", false)
            .unwrap()
    );
    assert_eq!(
        Status::Missing,
        restarted
            .status(&Fixture::scope(), "conversation", 0, 2, "one", false)
            .unwrap()
    );
    let Status::Finished {
        delta: WorkspaceDelta::Changed,
        overlap: false,
        report,
    } = settled
    else {
        panic!("unexpected result {settled:?}")
    };
    assert_eq!(report.changes.len(), 1);
    assert_eq!(
        report.changes[0].before_sha256,
        Some({
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(b"original"))
        })
    );
    let late = fixture.plan("printf stale > a.txt", 10000);
    assert!(owner.enter(&late, auth, None).is_err());
    assert_eq!(fixture.read("a.txt").as_deref(), Some("final"));
}

#[tokio::test]
async fn revoked_after_staging_leaves_original_bytes_and_no_inverse() {
    let _guard = file_store_test_lock();
    let fixture = Fixture::new();
    fixture.write("a", "before");
    let plan = fixture.plan("printf after > a", 10_000);
    let report = changes_of(&fixture.run(&plan, None).await, &plan);
    let (action, target) = restore_action(&report);
    let revoked = std::cell::Cell::new(false);
    let result = command_changes::restore(
        &target,
        &action,
        &fixture.context("revoke-at-stage"),
        || {
            if std::fs::read_dir(fixture.work.path())
                .unwrap()
                .flatten()
                .any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".agent-transaction-")
                })
            {
                revoked.set(true);
                return Err(desk_agent_protocol::AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                    message: "revoked".into(),
                    retryable: false,
                    safe_for_model: false,
                    error_code: None,
                });
            }
            Ok(())
        },
    )
    .unwrap();
    assert!(revoked.get());
    assert_eq!(
        result.results[0].outcome,
        CommandChangeRestoreOutcome::Failed
    );
    assert!(result.file_changes.changes.is_empty());
    assert_eq!(fixture.read("a").as_deref(), Some("after"));
    assert_eq!(std::fs::read_dir(fixture.work.path()).unwrap().count(), 1);
}
