use super::*;
use desk_agent_protocol::exec::{ExecFileChange, ExecFileChangeRoot};

const NOW: u64 = 1000;

fn fixture() -> PersistedAgentSession {
    let mut session =
        crate::file_model_input::tests::metadata_session(&["notes.txt", "other.txt"], false);
    session
        .capability_disclosure
        .reset_for_input(session.input_revision);
    let root = session.file_scope.records()[0].proposal.directory.clone();
    let grant = ExecSnapshotRoot::Grant {
        directory_request_id: "directory".into(),
        directory: root.clone(),
    };
    let cwd = ExecSnapshotRoot::Cwd {
        path: "/tmp/work".into(),
    };
    let cwd_dir = ObjectRef {
        token: "cwd-root".into(),
        ..root.clone()
    };
    let change = |root, path: &str| ExecFileChange {
        root,
        path: path.into(),
        kind: ExecFileChangeKind::Modified,
        before_sha256: Some("a".repeat(64)),
        after_sha256: Some("b".repeat(64)),
        size_bytes: 2,
        protected: true,
    };
    let binding = json!({"device_id":"device","recovery_id":"e".repeat(64),"source_message_id":"source-receipt","source_call_id":"snapshot","source_envelope_id":"original-envelope","roots":[
        ExecFileChangeRoot{root:grant,directory:root}, ExecFileChangeRoot{root:cwd,directory:cwd_dir}],
        "entries":[change(0,"notes.txt"),change(1,"notes.txt"),change(0,"other.txt"),change(1,"sub/binary.bin")],
        "truncated":false,"outcome_unknown":false,"observed_restore_calls":[],"conflicts":{},"cwd_aliases":{"d7":1}});
    session
        .ui_references
        .files
        .changes
        .insert("c1".into(), serde_json::from_value(binding).unwrap());
    session
}

fn freeze(session: &PersistedAgentSession, mut value: Value) -> Result<ToolCall, AgentError> {
    freeze_restore_input(session, "device", &mut value, NOW)?;
    Ok(ToolCall {
        id: "restore".into(),
        name: RESTORE_CHANGES_TOOL.into(),
        arguments_json: value.to_string(),
    })
}

#[test]
fn frozen_multi_root_approval_partitions_only_revoked_roots() {
    let mut session = fixture();
    let model = json!({"change":"c1","files":["f1",{"directory":"d1","path":"notes.txt"},{"directory":"d7","path":"notes.txt"}]});
    let call = freeze(&session, model.clone()).unwrap();
    let plan = TextMutationPreflight::restore_changes(
        &session,
        "device",
        ProductSurface::OssPersonalOwner,
        &call,
        true,
        NOW,
    )
    .unwrap();
    let review = review_restore_input(Some(plan.canonical_input_json())).unwrap();
    assert_eq!(review.entries.len(), 2);
    let approval = review.projection();
    assert_eq!(
        approval["files"][0]["root"],
        session.file_scope.records()[0].proposal.canonical_path
    );
    assert_eq!(approval["files"][1]["root"], "/tmp/work");
    assert_eq!(approval["files"][0]["path"], approval["files"][1]["path"]);
    assert_ne!(review.entries[0].root, review.entries[1].root);
    assert_eq!(review.entries[0].rel_path, review.entries[1].rel_path);
    assert_eq!(plan.resource_scope().len(), 2);
    let mut view: Value = serde_json::from_str(plan.canonical_input_json()).unwrap();
    project_restore_input(&mut view);
    assert_eq!(view, model);
    assert!(crate::file_handles::directory_request_id(&session, "d7", "device", NOW).is_err());
    let original_scope = plan.resource_scope().to_vec();
    let subject = session
        .file_scope_subject(&session.actor_id, "device", &session.conversation_id)
        .unwrap();
    session
        .file_scope
        .revoke(&subject, session.file_scope.revision(), "directory")
        .unwrap();
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        assert!(
            TextMutationPreflight::restore_changes(&session, "device", surface, &call, true, NOW)
                .is_err()
        );
        let active =
            TextMutationPreflight::restore_dispatch(&session, "device", surface, &call, true, NOW)
                .unwrap();
        let FilePatchAction::RestoreChanges { entries, .. } = active.action() else {
            panic!()
        };
        assert_eq!(entries, &review.entries[1..]);
        assert_eq!(active.resource_scope(), original_scope);
        assert_eq!(active.target(), &entries[0].target);
        assert_eq!(active.canonical_input_json(), plan.canonical_input_json());
        assert_eq!(
            super::super::frozen_resources(
                &call,
                active.target(),
                &ComputerActionKind::File(active.action().clone())
            )
            .unwrap(),
            original_scope
        );
        use desk_agent_protocol::exec::{
            CommandChangeRestoreOutcome, ExecFileChanges, ExecSnapshotOutcome,
            ExecSnapshotSkipReason, RestoreChangeResult, RestoreChangesOutput,
        };
        let executed = RestoreChangesOutput {
            results: vec![RestoreChangeResult {
                root: entries[0].root.clone(),
                authorization_source: entries[0].authorization_source,
                rel_path: entries[0].rel_path.clone(),
                outcome: CommandChangeRestoreOutcome::Conflict,
            }],
            file_changes: ExecFileChanges {
                snapshot: ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::StorageUnavailable),
                recovery_id: None,
                started_at_unix_ms: 1,
                finished_at_unix_ms: 2,
                roots: vec![],
                changes: vec![],
                truncated: false,
            },
        };
        executed.validate_for(entries).unwrap();
        let mut forged = executed.clone();
        forged.results[0].outcome = CommandChangeRestoreOutcome::Revoked;
        assert!(forged.validate_for(entries).is_err());
        let completed = ComputerActionCompleted {
            work_id: "work".into(),
            action_request_id: call.id.clone(),
            execution_generation: "generation".into(),
            result: ComputerActionResultClass::Verified,
            facts: vec![],
            message: None,
            output: Some(ComputerActionOutput::RestoreChanges(executed)),
        };
        let settled = crate::provider_preflight::text_file::settle_restore_completion(
            active.canonical_input_json(),
            &completed,
        )
        .unwrap();
        let Some(ComputerActionOutput::RestoreChanges(output)) = settled.output else {
            panic!()
        };
        assert_eq!(output.results.len(), 2);
        assert_eq!(output.results[0].root, review.entries[0].root);
        assert_eq!(
            output.results[0].outcome,
            CommandChangeRestoreOutcome::Revoked
        );
        assert_eq!(output.results[1].root, review.entries[1].root);
        assert_eq!(
            output.results[1].outcome,
            CommandChangeRestoreOutcome::Conflict
        );
        let rejected =
            TextMutationPreflight::restore_dispatch(&session, "device", surface, &call, false, NOW)
                .err()
                .unwrap();
        assert_eq!(rejected.kind, AgentErrorKind::PermissionDenied);
        assert!(rejected.message.contains("directory") && rejected.message.contains("/tmp/work"));
    }
}

#[test]
fn missing_restore_receipt_invalidates_only_selected_versions_once() {
    let mut session = fixture();
    let file = ObjectRef {
        token: "file-notes.txt".into(),
        snapshot_id: "read".into(),
        object_kind: ObjectKind::File,
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    crate::file_handles::tests::read(&mut session, "read-first", "original", &file);
    let native = freeze(
        &session,
        json!({"change":"c1","files":[{"directory":"d1","path":"notes.txt"}]}),
    )
    .unwrap();
    let original = ToolCall {
        arguments_json: json!({"change":"c1","files":["f1"]}).to_string(),
        ..native.clone()
    };
    crate::file_handles::remember_call(&mut session, &original, &native);
    assert!(
        crate::file_handles::file(&session, "f1", "device", NOW)
            .unwrap()
            .version
            .is_some()
    );
    session.ui_references.unknown_file_outcome(&native.id);
    assert!(
        crate::file_handles::file(&session, "f1", "device", NOW)
            .unwrap()
            .version
            .is_none()
    );
    crate::file_handles::tests::read(&mut session, "read-again", "observed", &file);
    session.ui_references.unknown_file_outcome(&native.id);
    assert!(
        crate::file_handles::file(&session, "f1", "device", NOW)
            .unwrap()
            .version
            .is_some()
    );
}

#[test]
fn truncated_or_unverifiable_selections_fail_before_approval() {
    let mut session = fixture();
    session
        .ui_references
        .files
        .changes
        .get_mut("c1")
        .unwrap()
        .truncated = true;
    assert!(freeze(&session, json!({"change":"c1"})).is_err());
    assert!(
        freeze(
            &session,
            json!({"change":"c1","files":[{"directory":"d7","path":"sub/binary.bin"}]})
        )
        .is_ok()
    );
    for invalid in [
        json!({"change":"e".repeat(64),"files":["f1"]}),
        json!({"change":"cur1","files":["f1"]}),
        json!({"change":"c1","files":[]}),
        json!({"change":"c1","files":["f1"],"overwrite":["f2"]}),
        json!({"change":"c1","files":[{"directory":"d7","path":"notes.txt"}],"overwrite":[{"directory":"d7","path":"notes.txt"}]}),
        json!({"change":"c1","files":[{"directory":"d7","path":"../notes.txt"}]}),
        json!({"change":"c1","record":{},"files":["f1"]}),
    ] {
        assert!(freeze(&session, invalid.clone()).is_err(), "{invalid}");
    }
    let mut wrong_device = json!({"change":"c1","files":["f1"]});
    assert!(freeze_restore_input(&session, "other", &mut wrong_device, NOW).is_err());
    let call = freeze(&session, json!({"change":"c1","files":["f1"]})).unwrap();
    let mut malformed: Value = serde_json::from_str(&call.arguments_json).unwrap();
    malformed["record"]["entries"][0]["after_sha256"] = json!("bad");
    assert!(review_restore_input(Some(&malformed.to_string())).is_none());
    let mut oversized = review_restore_input(Some(&call.arguments_json))
        .unwrap()
        .entries;
    let template = oversized[0].clone();
    for i in 0..160 {
        oversized.push(RestoreChangeEntry {
            rel_path: format!("long-entry-{i}"),
            ..template.clone()
        });
    }
    assert!(check_restore_budget(&"a".repeat(64), &oversized).is_err());
}

#[test]
fn overwrite_requires_a_later_read_and_freezes_its_identity_and_lineage() {
    let mut session = fixture();
    let read_args =
        json!({"change":"c1","files":[{"directory":"d1","path":"notes.txt"}],"overwrite":["f1"]});
    assert!(freeze(&session, read_args.clone()).is_err());
    let file = ObjectRef {
        token: "file-notes.txt".into(),
        snapshot_id: "before".into(),
        object_kind: ObjectKind::File,
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    crate::file_handles::tests::read(&mut session, "old-read", "old", &file);
    use desk_agent_protocol::exec::{
        CommandChangeRestoreOutcome, ExecFileChanges, ExecSnapshotOutcome, ExecSnapshotSkipReason,
        RestoreChangeResult, RestoreChangesOutput,
    };
    let prior = freeze(&session, json!({"change":"c1","files":["f1"]})).unwrap();
    let entry = review_restore_input(Some(&prior.arguments_json))
        .unwrap()
        .entries
        .remove(0);
    let output = ComputerActionCompleted {
        work_id: "restore-work".into(),
        action_request_id: "prior-restore".into(),
        execution_generation: "generation".into(),
        result: ComputerActionResultClass::Verified,
        message: None,
        facts: Vec::new(),
        output: Some(ComputerActionOutput::RestoreChanges(RestoreChangesOutput {
            results: vec![RestoreChangeResult {
                root: entry.root,
                authorization_source: entry.authorization_source,
                rel_path: entry.rel_path,
                outcome: CommandChangeRestoreOutcome::Conflict,
            }],
            file_changes: ExecFileChanges {
                snapshot: ExecSnapshotOutcome::Skipped(ExecSnapshotSkipReason::StorageUnavailable),
                recovery_id: None,
                started_at_unix_ms: 1,
                finished_at_unix_ms: 2,
                roots: vec![],
                changes: vec![],
                truncated: false,
            },
        })),
    };
    let conflict = crate::file_handles::tests::observed(
        &mut session,
        RESTORE_CHANGES_TOOL,
        "prior-restore",
        json!({"change":"c1","files":["f1"]}),
        serde_json::from_str(&prior.arguments_json).unwrap(),
        json!(output),
    );
    let conflict_envelope = conflict
        .trusted_tool_result()
        .data_envelope
        .as_ref()
        .unwrap()
        .envelope_id
        .clone();
    assert!(freeze(&session, read_args.clone()).is_err());
    let observed = ObjectRef {
        token: "read-version".into(),
        snapshot_id: "same-name".into(),
        ..file
    };
    crate::file_handles::tests::read(&mut session, "new-read", "new", &observed);
    {
        let original = session.ui_references.files.changes["c1"].entries[0]
            .before_sha256
            .clone();
        session
            .ui_references
            .files
            .changes
            .get_mut("c1")
            .unwrap()
            .entries[0]
            .before_sha256 = Some(format!("{:x}", Sha256::digest(b"new")));
        let error = freeze(
            &session,
            json!({"change":"c1","files":["f1","f2"],"overwrite":["f1"]}),
        )
        .unwrap_err();
        assert!(error.message.contains("already contains") && error.message.contains("notes.txt"));
        assert!(freeze(&session, json!({"change":"c1","files":["f2"]})).is_ok());
        session
            .ui_references
            .files
            .changes
            .get_mut("c1")
            .unwrap()
            .entries[0]
            .before_sha256 = original;
    }
    let saved = session.encode_json_for_storage().unwrap();
    let reopened = PersistedAgentSession::decode_boxed_json(&saved).unwrap();
    let call = freeze(&reopened, read_args).unwrap();
    let plan = TextMutationPreflight::restore_changes(
        &reopened,
        "device",
        ProductSurface::ManagerPersonalOwner,
        &call,
        true,
        NOW,
    )
    .unwrap();
    let review = review_restore_input(Some(plan.canonical_input_json())).unwrap();
    let overwrite = review.entries[0].overwrite.as_ref().unwrap();
    assert_eq!(overwrite.read_call_id, "new-read");
    assert_eq!(overwrite.file, observed);
    assert_eq!(overwrite.sha256, format!("{:x}", Sha256::digest(b"new")));
    let sources = restore_source_envelope_ids(&reopened, "device", &call).unwrap();
    assert!(sources.contains(&conflict_envelope));
    assert!(sources.contains(&"original-envelope".to_owned()));
    assert_eq!(sources.len(), 3);
}

#[test]
fn overwrite_evidence_reload_fits_small_stacks() {
    for mib in [1, 2] {
        std::thread::Builder::new()
            .stack_size(mib * 1024 * 1024)
            .spawn(overwrite_requires_a_later_read_and_freezes_its_identity_and_lineage)
            .unwrap()
            .join()
            .unwrap();
    }
}
