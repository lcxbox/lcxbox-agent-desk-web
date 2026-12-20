//! Device receipts for host transport tests of a create and its approved undo.
use super::*;
use desk_agent_protocol::{
    computer_use::{
        ComputerActionOutput, FileRecoveryDescriptor, SealedComputerActionPlan, TextCreateOutput,
    },
    exec::{
        CommandChangeRestoreOutcome, ExecFileChange, ExecFileChangeKind, ExecFileChangeRoot,
        ExecFileChanges, ExecSnapshotOutcome, RestoreChangeResult, RestoreChangesOutput,
    },
};

pub fn created(artifact: CreatedFileArtifactOutput) -> ComputerActionOutput {
    ComputerActionOutput::TextCreate(TextCreateOutput {
        artifact: Some(artifact),
        recovery: FileRecoveryDescriptor {
            recovery_id: "a".repeat(64),
            created_at_unix_ms: 1,
            expires_at_unix_ms: u64::MAX,
            cleanup_pending: false,
        },
    })
}

pub fn restored(plan: &SealedComputerActionPlan) -> ComputerActionOutput {
    let [step] = plan.actions.as_slice() else {
        panic!("restore action missing")
    };
    let ComputerActionKind::File(FilePatchAction::RestoreChanges {
        recovery_id,
        entries,
    }) = &step.action
    else {
        panic!("expected approved restore")
    };
    assert_eq!(recovery_id, &"a".repeat(64));
    let [entry] = entries.as_slice() else {
        panic!("single approved file")
    };
    assert_eq!(step.target, entry.target);
    assert_eq!(entry.target.token, "selected-output");
    assert_eq!(entry.rel_path, "selected.txt");
    assert_eq!(entry.kind, ExecFileChangeKind::Added);
    assert_eq!(
        entry.after_sha256,
        Some(format!("{:x}", Sha256::digest(b"owner content")))
    );
    assert!(entry.overwrite.is_none());
    let output = RestoreChangesOutput {
        results: vec![RestoreChangeResult {
            root: entry.root.clone(),
            authorization_source: entry.authorization_source,
            rel_path: entry.rel_path.clone(),
            outcome: CommandChangeRestoreOutcome::Restored,
        }],
        file_changes: ExecFileChanges {
            snapshot: ExecSnapshotOutcome::Taken,
            recovery_id: Some("b".repeat(64)),
            started_at_unix_ms: 2,
            finished_at_unix_ms: 3,
            roots: vec![ExecFileChangeRoot {
                root: entry.root.clone(),
                directory: entry.target.clone(),
            }],
            changes: vec![ExecFileChange {
                recreation: None,
                root: 0,
                path: entry.rel_path.clone(),
                kind: ExecFileChangeKind::Deleted,
                before_sha256: entry.after_sha256.clone(),
                after_sha256: None,
                size_bytes: 13,
                protected: true,
            }],
            truncated: false,
        },
    };
    output.validate_for(entries).unwrap();
    ComputerActionOutput::RestoreChanges(output)
}

pub fn assert_reversible(session: &crate::session::PersistedAgentSession, device: &str, now: u64) {
    let mut call = serde_json::json!({"change":"c2"});
    freeze_restore_input(session, device, &mut call, now).unwrap();
    let review = review_restore_input(Some(&call.to_string())).unwrap();
    assert_eq!(review.entries.len(), 1);
    assert_eq!(review.entries[0].rel_path, "selected.txt");
    assert_eq!(review.entries[0].inverse_kind(), ExecFileChangeKind::Added);
    assert_eq!(call["record"]["recovery_id"], "b".repeat(64));
}
