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
        recreation: None,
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
    assert_eq!(review.change, "c1");
    assert_eq!(review.entries.len(), 2);
    let approval = review.projection();
    assert_eq!(approval["change"], "c1");
    assert!(review_restore_input(Some(&json!({"record": {}}).to_string())).is_none());
    let mut bad_change: Value = serde_json::from_str(plan.canonical_input_json()).unwrap();
    bad_change["change"] = json!("c0");
    assert!(review_restore_input(Some(&bad_change.to_string())).is_none());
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
        assert!(
            rejected.message.contains("d1")
                && !rejected.message.contains("directory")
                && !rejected.message.contains("/tmp/work")
                && !rejected.message.contains("notes.txt"),
            "model-facing revocation error must use dN handle without leaking paths: {}",
            rejected.message
        );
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
            recreation: None,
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
        assert!(
            error.message.contains("already contains")
                && error.message.contains("f1")
                && !error.message.contains("notes.txt"),
            "model-facing overwrite error must identify handle without leaking filename: {}",
            error.message
        );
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

#[test]
fn overwrite_rejects_read_from_different_model_destination() {
    let mut session = fixture();
    let observed = ObjectRef {
        token: "file-notes-new".into(),
        snapshot_id: "new-read".into(),
        object_kind: ObjectKind::File,
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    let first_root = session.ui_references.files.changes["c1"].roots[0]
        .root
        .clone();
    let conflict = crate::file_handles::tests::observed(
        &mut session,
        RESTORE_CHANGES_TOOL,
        "first-restore",
        json!({"change":"c1","files":["f1"]}),
        json!({"change":"c1"}),
        json!(ComputerActionCompleted {
            work_id: "work".into(),
            action_request_id: "first-restore".into(),
            execution_generation: "gen".into(),
            result: ComputerActionResultClass::Verified,
            facts: vec![],
            message: None,
            output: Some(ComputerActionOutput::RestoreChanges(
                desk_agent_protocol::exec::RestoreChangesOutput {
                    results: vec![desk_agent_protocol::exec::RestoreChangeResult {
                        root: first_root,
                        authorization_source: RestoreAuthorizationSource::DirectoryGrant,
                        rel_path: "notes.txt".into(),
                        outcome: desk_agent_protocol::exec::CommandChangeRestoreOutcome::Conflict,
                    }],
                    file_changes: desk_agent_protocol::exec::ExecFileChanges {
                        snapshot: desk_agent_protocol::exec::ExecSnapshotOutcome::Skipped(
                            desk_agent_protocol::exec::ExecSnapshotSkipReason::StorageUnavailable,
                        ),
                        recovery_id: None,
                        started_at_unix_ms: 1,
                        finished_at_unix_ms: 2,
                        roots: vec![],
                        changes: vec![],
                        truncated: false,
                    },
                },
            )),
        }),
    );
    assert!(conflict.data_envelope.is_some());
    crate::file_handles::tests::read(&mut session, "new-read", "new", &observed);
    // Restrict the read envelope to a different model destination than the owner requirement.
    let other_destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
        connection_id: "other-conn".into(),
        connection_revision: 9,
        model_id: "other-model".into(),
        profile_revision: 1,
    };
    session
        .conversation
        .last_mut()
        .unwrap()
        .data_envelope
        .as_mut()
        .unwrap()
        .allowed_destinations = vec![other_destination];
    let err = freeze(
        &session,
        json!({"change":"c1","files":["f1"],"overwrite":["f1"]}),
    )
    .unwrap_err();
    assert_eq!(err.kind, AgentErrorKind::InvalidInput);
}

#[test]
fn unknown_delete_allows_recreate_without_overwrite_and_review_projection_hides_ids() {
    let mut session = fixture();
    {
        let binding = session.ui_references.files.changes.get_mut("c1").unwrap();
        binding.outcome_unknown = true;
        binding.entries[0].kind = ExecFileChangeKind::Deleted;
        binding.entries[0].after_sha256 = None;
    }
    // An unknown delete can safely attempt recreate without a verified overwrite read.
    let delete_call = freeze(&session, json!({"change":"c1","files":["f1"]})).unwrap();
    let delete_review = review_restore_input(Some(&delete_call.arguments_json)).unwrap();
    assert_eq!(
        delete_review.projection()["files"][0]["overwrite"],
        json!(false)
    );
    // An unknown edit still requires overwrite.
    assert!(freeze(&session, json!({"change":"c1","files":["f2"]})).is_err());

    // Review projection must not expose raw read_call_id or approved_current_sha256.
    let observed = ObjectRef {
        token: "file-notes-new".into(),
        snapshot_id: "new-read".into(),
        object_kind: ObjectKind::File,
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    let source = crate::chat::ChatMessage::tool_result("source-receipt", "snapshot", "{}");
    let mut source = source;
    source.data_envelope = Some(
        session
            .conversation
            .last()
            .unwrap()
            .data_envelope
            .clone()
            .unwrap(),
    );
    session.conversation.push(source);
    crate::file_handles::tests::read(&mut session, "new-read", "new", &observed);
    let overwrite_call = freeze(
        &session,
        json!({"change":"c1","files":["f1"],"overwrite":["f1"]}),
    )
    .unwrap();
    let projection = review_restore_input(Some(&overwrite_call.arguments_json))
        .unwrap()
        .projection();
    assert_eq!(projection["files"][0]["overwrite"], json!(true));
    assert!(!projection.to_string().contains("new-read"));
    assert!(!projection.to_string().contains("approved_current_sha256"));
}

#[test]
fn review_evidence_projection_strips_exec_and_restore_internal_fields() {
    let session = fixture();
    let exec_evidence = json!({
        "Exec": {
            "stdout": "ok",
            "file_changes": {
                "snapshot": "taken",
                "recovery_id": "e".repeat(64),
                "started_at_unix_ms": 1,
                "finished_at_unix_ms": 2,
                "roots": [{
                    "root": {
                        "kind": "grant",
                        "directory_request_id": "directory",
                        "directory": {
                            "token": "secret-token",
                            "snapshot_id": "snap",
                            "object_kind": "directory",
                            "expires_at": "2099-01-01T00:00:00Z"
                        }
                    },
                    "directory": {
                        "token": "secret-token",
                        "snapshot_id": "snap",
                        "object_kind": "directory",
                        "expires_at": "2099-01-01T00:00:00Z"
                    }
                }],
                "changes": [{
                    "root": 0,
                    "path": "notes.txt",
                    "kind": "modified",
                    "before_sha256": "a".repeat(64),
                    "after_sha256": "b".repeat(64),
                    "size_bytes": 3,
                    "protected": true
                }],
                "truncated": false
            }
        }
    });
    let restore_evidence = json!({
        "work_id": "work-1",
        "action_request_id": "req-1",
        "execution_generation": "gen-1",
        "result": "verified",
        "facts": [],
        "output": {
            "kind": "restore_changes",
            "value": {
                "results": [{
                    "root": {
                        "kind": "grant",
                        "directory_request_id": "directory",
                        "directory": {
                            "token": "secret-token",
                            "snapshot_id": "snap",
                            "object_kind": "directory",
                            "expires_at": "2099-01-01T00:00:00Z"
                        }
                    },
                    "authorization_source": "directory_grant",
                    "rel_path": "notes.txt",
                    "outcome": "restored"
                }],
                "file_changes": {
                    "snapshot": "taken",
                    "recovery_id": "f".repeat(64),
                    "started_at_unix_ms": 1,
                    "finished_at_unix_ms": 2,
                    "roots": [],
                    "changes": [{
                        "root": 0,
                        "path": "notes.txt",
                        "kind": "modified",
                        "before_sha256": "b".repeat(64),
                        "after_sha256": "a".repeat(64),
                        "size_bytes": 3,
                        "protected": true
                    }],
                    "truncated": false
                }
            }
        }
    });
    let review_json = json!({
        "tool_name": "restore_changes",
        "context": {
            "evidence": [
                {"event_id": "ev-exec", "trust": "untrusted_content", "text": exec_evidence.to_string()},
                {"event_id": "ev-restore", "trust": "untrusted_content", "text": restore_evidence.to_string()}
            ]
        }
    });
    let mut message = crate::chat::ChatMessage::text(
        "review",
        crate::chat::ChatRole::User,
        format!("<candidate_json>\n{review_json}\n</candidate_json>"),
    );
    crate::ui_model_ids::project_model_message(
        &mut message,
        Some(&session.ui_references),
        &[],
        crate::model_profile::ModelUseCase::Approval,
    );
    for forbidden in [
        "recovery_id",
        "directory_request_id",
        "before_sha256",
        "after_sha256",
        "secret-token",
        "work_id",
        "action_request_id",
        "execution_generation",
    ] {
        assert!(
            !message.text.contains(forbidden),
            "review evidence leaked {forbidden}: {}",
            message.text
        );
    }
}

#[test]
fn validate_text_create_completion_enforces_digest_size_index_and_not_started() {
    use desk_agent_protocol::computer_use::{
        ComputerActionStepFact, CreatedFileArtifactOutput, FileRecoveryDescriptor, TextCreateOutput,
    };
    use sha2::{Digest, Sha256};

    let content = "hello";
    let digest = format!("{:x}", Sha256::digest(content.as_bytes()));
    let artifact = CreatedFileArtifactOutput {
        file: ObjectRef {
            token: "created-file".into(),
            snapshot_id: "snap".into(),
            object_kind: ObjectKind::File,
            expires_at: "2099-01-01T00:00:00Z".into(),
        },
        file_name: "notes.txt".into(),
        media_type: crate::provider_preflight::TEXT_ARTIFACT_MEDIA_TYPE.into(),
        size_bytes: content.len() as u64,
        digest_sha256: digest.clone(),
        content: desk_agent_protocol::data_lineage::ContentRef::Artifact {
            artifact_id: "created-file".into(),
            sha256: digest,
            size_bytes: content.len() as u64,
            media_type: crate::provider_preflight::TEXT_ARTIFACT_MEDIA_TYPE.into(),
        },
    };
    let mut ok = ComputerActionCompleted {
        work_id: "w".into(),
        action_request_id: "c".into(),
        execution_generation: "g".into(),
        result: ComputerActionResultClass::Verified,
        facts: vec![ComputerActionStepFact {
            index: 0,
            changed: true,
            verified: true,
            summary: "created".into(),
        }],
        message: None,
        output: Some(ComputerActionOutput::TextCreate(TextCreateOutput {
            recovery: FileRecoveryDescriptor {
                recovery_id: "c".repeat(64),
                created_at_unix_ms: 1,
                expires_at_unix_ms: 2,
                cleanup_pending: false,
            },
            artifact: Some(artifact),
        })),
    };
    assert!(
        crate::provider_preflight::validate_text_create_completion("notes.txt", content, &ok, 10)
            .is_ok()
    );
    assert!(
        crate::provider_preflight::validate_text_create_completion("notes.txt", "other", &ok, 10)
            .is_err()
    );
    ok.facts[0].index = 1;
    assert!(
        crate::provider_preflight::validate_text_create_completion("notes.txt", content, &ok, 10)
            .is_err()
    );
    let bad_not_started = ComputerActionCompleted {
        result: ComputerActionResultClass::DefinitelyNotStarted,
        facts: vec![ComputerActionStepFact {
            index: 0,
            changed: true,
            verified: false,
            summary: "created".into(),
        }],
        output: None,
        ..ok
    };
    assert!(
        crate::provider_preflight::validate_text_create_completion(
            "notes.txt",
            content,
            &bad_not_started,
            10,
        )
        .is_err()
    );
}

#[test]
fn unknown_file_outcome_clears_single_file_call_so_replay_preserves_later_read() {
    let mut session = fixture();
    let file_ref = ObjectRef {
        token: "file-notes.txt".into(),
        snapshot_id: "read-1".into(),
        object_kind: ObjectKind::File,
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    crate::file_handles::tests::read(&mut session, "read-1", "v1", &file_ref);
    let update = ToolCall {
        id: "upd-1".into(),
        name: UPDATE_TEXT_TOOL.into(),
        arguments_json: json!({"file":"f1"}).to_string(),
    };
    crate::file_handles::remember_call(&mut session, &update, &update);
    session.ui_references.unknown_file_outcome("upd-1");
    assert!(
        crate::file_handles::file(&session, "f1", "device", NOW)
            .unwrap()
            .version
            .is_none()
    );
    crate::file_handles::tests::read(&mut session, "read-2", "v2", &file_ref);
    // Replaying unknown_file_outcome for the earlier call must not wipe the later read.
    session.ui_references.unknown_file_outcome("upd-1");
    assert_eq!(
        crate::file_handles::file(&session, "f1", "device", NOW)
            .unwrap()
            .version
            .as_ref()
            .map(|v| v.message_id.as_str()),
        Some("receipt-read-2")
    );
}

#[test]
fn input_snapshot_requires_explicit_files_and_freezes_the_real_report() {
    let mut s = fixture();
    let binding = s.ui_references.files.changes.get_mut("c1").unwrap();
    binding.source_call_id.clear();
    binding.input_report = Some(crate::change_handles::InputReportSource {
        event_id: "event".into(),
        input_seq: 2,
        started_at_ms: 5,
        finished_at_ms: 8,
    });
    assert!(freeze(&s, json!({"change":"c1"})).is_err());
    let call = freeze(
        &s,
        json!({"change":"c1","files":[{"directory":"d1","path":"notes.txt"}]}),
    )
    .unwrap();
    let review = review_restore_input(Some(&call.arguments_json)).unwrap();
    assert_eq!(review.input_snapshot_seq, Some(2));
    assert!(review.source_result_call_id.is_empty());
    assert_eq!(review.entries.len(), 1);
    s.ui_references
        .files
        .changes
        .get_mut("c1")
        .unwrap()
        .input_report
        .as_mut()
        .unwrap()
        .event_id = "another".into();
    assert!(
        TextMutationPreflight::restore_changes(
            &s,
            "device",
            ProductSurface::OssPersonalOwner,
            &call,
            true,
            NOW
        )
        .is_err()
    );
}
