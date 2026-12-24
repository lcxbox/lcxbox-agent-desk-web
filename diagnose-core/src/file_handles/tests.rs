use super::*;
use crate::session::AgentSessionSurface;
use desk_agent_protocol::{
    AgentScope, OperationOutput, ReadContextOutput,
    computer_use::{
        DirectoryEntryProjection, FileDirectoryResolveOutput, FileMetadataProjection, ObjectKind,
        ObjectRef,
    },
};
use serde_json::json;

pub(crate) fn session() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "test-run",
        "owner",
        "device",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "now",
    );
    session.adopt_client_metadata(Some("test"), AgentSessionSurface::AiAgent);
    session
}

pub(crate) fn observed(
    session: &mut PersistedAgentSession,
    tool: &str,
    call_id: &str,
    args: Value,
    resolved: Value,
    value: Value,
) -> ChatMessage {
    let original = ToolCall {
        id: call_id.into(),
        name: tool.into(),
        arguments_json: args.to_string(),
    };
    remember_call(
        session,
        &original,
        &ToolCall {
            arguments_json: resolved.to_string(),
            ..original.clone()
        },
    );
    let mut history = crate::result_model_ids::tests::evidence(tool, call_id, args, value);
    let mut receipt = history.pop().unwrap();
    receipt.message_id = format!("receipt-{call_id}");
    receipt
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some(format!("device:{call_id}"));
    let mut assistant = history.pop().unwrap();
    assistant.message_id = format!("assistant-{call_id}");
    if session.conversation.is_empty() {
        session.conversation.push(history.pop().unwrap());
    }
    session.conversation.extend([assistant, receipt.clone()]);
    session.observe_references().unwrap();
    receipt
}

pub(crate) fn list(
    session: &mut PersistedAgentSession,
    call_id: &str,
    root: &ObjectRef,
    grant: &str,
) -> ChatMessage {
    let entry = |name: &str, exact: Option<&str>, dir: bool| DirectoryEntryProjection {
        exact_name: exact.map(str::to_owned),
        relative_path: None,
        display_name: name.into(),
        is_directory: dir,
        parent_snapshot_id: root.snapshot_id.clone(),
        byte_len: None,
        modified_at: None,
        object_ref: (!dir).then(|| ObjectRef {
            token: format!("file-{call_id}"),
            snapshot_id: "epoch".into(),
            object_kind: ObjectKind::File,
            expires_at: "2099-01-01T00:00:00Z".into(),
        }),
    };
    let output = FileMetadataInspectOutput {
        snapshot_id: "page".into(),
        entries: vec![FileMetadataProjection {
            object_ref: root.clone(),
            display_name: "root".into(),
            is_directory: true,
            byte_len: None,
            modified_at: None,
        }],
        directory_entries: vec![
            entry("notes.txt", Some("notes.txt"), false),
            entry("child", Some("child"), true),
            entry("bad�", None, true),
        ],
        next_cursor: Some(format!("cursor-{call_id}")),
        pagination_consistency: Some("best_effort".into()),
        pagination_id: Some("private-pagination".into()),
        truncated: true,
    };
    observed(
        session,
        "inspect_files",
        call_id,
        json!({}),
        json!({"directory_request_id":grant}),
        json!(OperationOutput::ReadContext(
            ReadContextOutput::FileMetadataInspect(output)
        )),
    )
}

#[test]
fn listing_handles_survive_relisting_storage_and_child_approval() {
    let mut s = session();
    let root = crate::file_model_input::tests::approve_directory(&mut s, "root-grant");
    let mut first = list(&mut s, "list1", &root, "root-grant");
    crate::ui_model_ids::project_result_view(&mut first, Some(&s.ui_references), None);
    let shown: Value = serde_json::from_str(&first.text).unwrap();
    assert_eq!(shown["directory"], "d1");
    assert_eq!(shown["files"][0]["file"], "f1");
    assert_eq!(shown["directories"][0]["directory"], "d2");
    assert_eq!(shown["directories"][0]["name"], "child");
    assert!(shown["directories"][0].get("is_directory").is_none());
    assert!(shown["directories"][1].get("directory").is_none());
    assert!(shown["directories"][1]["notice"].is_string());
    assert_eq!(shown["next_cursor"], "cur1");
    assert!(!first.text.contains("root-grant"));
    assert!(!first.text.contains("file-list1"));
    let second = list(&mut s, "list2", &root, "root-grant");
    assert_eq!(
        s.ui_references
            .file_alias_for_message(&second.message_id, Some("notes.txt")),
        Some("f1")
    );
    assert!(directory_request_id(&s, "d2", "device", 1).is_err());
    let request = ToolCall {
        name: "request_directory".into(),
        id: "request".into(),
        arguments_json: json!({"directory":"d2","purpose":"inspect source"}).to_string(),
    };
    let (_, input, target) = crate::directory_tools::parse_for_request(&request, &s, 1).unwrap();
    assert_eq!(
        target,
        FileDirectoryResolveParams::Child {
            parent: root.clone(),
            parent_path: "/private/tmp/root-grant".into(),
            name: "child".into()
        }
    );
    let proof = FileDirectoryResolveOutput {
        canonical_path: "/private/tmp/root-grant/child".into(),
        directory: ObjectRef {
            token: "child-object".into(),
            ..root.clone()
        },
        verified_files: Vec::new(),
    };
    let proposal = crate::directory_tools::proposal("child-grant".into(), input, proof);
    assert_eq!(proposal.source_directory_handle.as_deref(), Some("d2"));
    let subject = s
        .file_scope_subject(&s.actor_id, &s.device_id, &s.conversation_id)
        .unwrap();
    s.file_scope
        .propose(&subject, s.file_scope.revision(), proposal, 1)
        .unwrap();
    s.file_scope
        .decide(&subject, s.file_scope.revision(), "child-grant", true, 1)
        .unwrap();
    s.observe_references().unwrap();
    let mut s: PersistedAgentSession =
        serde_json::from_str(&s.encode_json_for_storage().unwrap()).unwrap();
    assert_eq!(
        directory_request_id(&s, "d2", "device", 1).unwrap(),
        "child-grant"
    );
    assert_eq!(
        file(&s, "f1", "device", 1).unwrap().listing.as_deref(),
        Some("receipt-list2")
    );
    assert!(file(&s, "f1", "other", 1).is_err());
    s.file_scope
        .revoke(&subject, s.file_scope.revision(), "child-grant")
        .unwrap();
    assert!(directory_request_id(&s, "d2", "device", 1).is_err());
    let other = crate::file_model_input::tests::approve_directory(&mut s, "other-root");
    let third = list(&mut s, "list3", &other, "other-root");
    assert_eq!(
        s.ui_references
            .file_alias_for_message(&third.message_id, Some("notes.txt")),
        Some("f2")
    );
}

#[test]
fn admitted_device_inference_agrees_for_nested_files_and_rejects_mixed_handles() {
    let mut s = session();
    s.device_id.clear();
    s.input_revision = 1;
    s.bind_agent_request_targets(vec!["a".into(), "b".into()])
        .unwrap();
    let a = s
        .ui_references
        .ensure_handle(false, "a", "root-a", Some("book.xlsx"))
        .unwrap();
    let b = s
        .ui_references
        .ensure_handle(false, "b", "root-b", Some("book.xlsx"))
        .unwrap();
    let mut tool = crate::ai_agent::ai_agent_provider_registry_ref()
        .capability_for_tool("inspect_spreadsheets")
        .unwrap()
        .registered_tool();
    crate::request_devices::add_target_selector(&mut tool, true);
    crate::ui_model_ids::project_tool(&mut tool.spec);
    crate::model_input::validate_format_reported(
        "inspect_spreadsheets",
        &tool.spec.parameters_schema,
        &json!({"sources":[{"file":a}]}),
    )
    .unwrap();
    let infer = |args: Value| {
        crate::request_devices::infer_single_target(
            &ToolCall {
                id: "pick".into(),
                name: "inspect_spreadsheets".into(),
                arguments_json: args.to_string(),
            },
            &s,
        )
    };
    let selected = infer(json!({"sources":[{"file":a}]})).unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&selected.arguments_json).unwrap()["target_ref"],
        "a"
    );
    assert!(infer(json!({"target_ref":"b","sources":[{"file":a}]})).is_err());
    assert!(infer(json!({"sources":[{"file":a},{"file":b}]})).is_err());
}

pub(crate) fn read(s: &mut PersistedAgentSession, id: &str, content: &str, file_ref: &ObjectRef) {
    use sha2::{Digest, Sha256};
    let output = FileContentReadOutput {
        segments: vec![],
        file: file_ref.clone(),
        relative_path: None,
        display_name: "notes.txt".into(),
        content_utf8: content.into(),
        byte_len: content.len() as u64,
        sha256: format!("{:x}", Sha256::digest(content.as_bytes())),
        total_lines: 1,
        start_line: 1,
        end_line: 1,
        truncated: false,
        next_start_byte: None,
        matches: vec![],
    };
    observed(
        s,
        "read_text_file",
        id,
        json!({"file":"f1"}),
        json!({"file_result_call_id":"list"}),
        json!(OperationOutput::ReadContext(
            ReadContextOutput::FileContentRead(output)
        )),
    );
}

#[test]
fn reload_and_freeze_verified_version_on_one_and_two_mib_stacks() {
    use desk_agent_protocol::{computer_use::CreatedFileArtifactOutput, data_lineage::ContentRef};
    use sha2::{Digest, Sha256};
    let mut s = session();
    let root = crate::file_model_input::tests::approve_directory(&mut s, "root-grant");
    let token = ObjectRef {
        token: "file-notes".into(),
        snapshot_id: "snapshot".into(),
        object_kind: ObjectKind::File,
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    let digest = format!("{:x}", Sha256::digest(b"one"));
    let media = crate::provider_preflight::TEXT_ARTIFACT_MEDIA_TYPE;
    let artifact = CreatedFileArtifactOutput {
        file: token.clone(),
        file_name: "notes.txt".into(),
        media_type: media.into(),
        size_bytes: 3,
        digest_sha256: digest.clone(),
        content: ContentRef::Artifact {
            artifact_id: "file-notes".into(),
            sha256: digest.clone(),
            size_bytes: 3,
            media_type: media.into(),
        },
    };
    let created = ComputerActionCompleted {
        work_id: "work".into(),
        action_request_id: "create".into(),
        execution_generation: "generation".into(),
        result: ComputerActionResultClass::Verified,
        facts: vec![],
        message: None,
        output: Some(ComputerActionOutput::TextCreate(
            desk_agent_protocol::computer_use::TextCreateOutput {
                recovery: desk_agent_protocol::computer_use::FileRecoveryDescriptor {
                    recovery_id: "c".repeat(64),
                    created_at_unix_ms: 1,
                    expires_at_unix_ms: 2,
                    cleanup_pending: false,
                },
                artifact: Some(artifact),
            },
        )),
    };
    observed(
        &mut s,
        "create_text_file",
        "create",
        json!({"file_name":"notes.txt","content_utf8":"one"}),
        json!({"directory_request_id":"root-grant"}),
        json!(created),
    );
    list(&mut s, "list", &root, "root-grant");
    read(&mut s, "read", "one", &token);
    assert_eq!(
        file(&s, "f1", "device", 1).unwrap().created.as_deref(),
        Some("receipt-create")
    );
    let encoded = s.encode_json_for_storage().unwrap();
    for mib in [1, 2] {
        let encoded = encoded.clone();
        let digest = digest.clone();
        std::thread::Builder::new()
            .stack_size(mib * 1024 * 1024)
            .spawn(move || {
                let s = PersistedAgentSession::decode_boxed_json(&encoded).unwrap();
                let b = file(&s, "f1", "device", 1).unwrap();
                assert_eq!(b.listing.as_deref(), Some("receipt-list"));
                assert_eq!(b.created.as_deref(), Some("receipt-create"));
                assert_eq!(b.version.as_ref().unwrap().message_id, "receipt-read");
                let proposal = ToolCall {
                    name: "delete_text_file".into(),
                    id: "delete".into(),
                    arguments_json: json!({"file":"f1"}).to_string(),
                };
                let resolved =
                    crate::ui_model_ids::resolve_session_call_with_context(&proposal, &s, 1, None)
                        .unwrap();
                let exact: Value = serde_json::from_str(&resolved.arguments_json).unwrap();
                assert_eq!(exact["expected_sha256"], digest);
                assert_eq!(exact["version_message_id"], "receipt-read");
                assert_eq!(exact["directory_request_id"], "root-grant");
                let saved = s.encode_json_for_storage().unwrap();
                let reopened = PersistedAgentSession::decode_boxed_json(&saved).unwrap();
                assert_eq!(file(&reopened, "f1", "device", 1).unwrap(), b);
            })
            .unwrap()
            .join()
            .unwrap();
    }
    let conflict = ToolCall {
        id: "late".into(),
        name: "delete_text_file".into(),
        arguments_json: json!({"file":"f1"}).to_string(),
    };
    remember_call(&mut s, &conflict, &conflict);
    let issuer = crate::chat::ChatMessage::agent_tool_calls(
        "late-issuer",
        "",
        vec![crate::chat::ToolCallRef {
            id: "late".into(),
            name: "delete_text_file".into(),
            arguments_json: conflict.arguments_json.clone(),
        }],
    );
    s.conversation.push(issuer);
    read(&mut s, "read2", "two", &token);
    let result = json!(ComputerActionCompleted {
        work_id: "work".into(),
        action_request_id: "delete".into(),
        execution_generation: "generation".into(),
        result: ComputerActionResultClass::VersionConflict,
        facts: vec![],
        message: None,
        output: None
    });
    let mut receipt = crate::result_model_ids::tests::evidence(
        "delete_text_file",
        "late",
        json!({"file":"f1"}),
        result,
    )
    .pop()
    .unwrap();
    receipt.message_id = "late-receipt".into();
    receipt
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some("device:late".into());
    s.conversation.push(receipt);
    s.observe_references().unwrap();
    let b = file(&s, "f1", "device", 1).unwrap();
    assert!(b.created.is_none());
    assert_eq!(b.version.as_ref().unwrap().message_id, "receipt-read2");
    s.ui_references.unknown_file_outcome("late");
    assert!(file(&s, "f1", "device", 1).unwrap().version.is_none());
    s.observe_references().unwrap();
    assert!(file(&s, "f1", "device", 1).unwrap().version.is_none());
}

#[test]
fn change_handles_survive_storage_and_only_cover_reported_protected_files() {
    use desk_agent_protocol::exec::{
        ExecFileChange, ExecFileChangeKind, ExecFileChangeRoot, ExecFileChanges,
        ExecSnapshotOutcome, ExecSnapshotRoot,
    };
    let mut s = session();
    let directory = crate::file_model_input::tests::approve_directory(&mut s, "grant");
    let root = ExecFileChangeRoot {
        root: ExecSnapshotRoot::Grant {
            directory_request_id: "grant".into(),
            directory: directory.clone(),
        },
        directory,
    };
    let mut report = ExecFileChanges {
        snapshot: ExecSnapshotOutcome::Taken,
        recovery_id: Some("a".repeat(64)),
        started_at_unix_ms: 1,
        finished_at_unix_ms: 2,
        roots: vec![root],
        changes: vec![],
        truncated: false,
    };
    let run = |s: &mut PersistedAgentSession, id: &str, report: &ExecFileChanges| {
        observed(
            s,
            crate::exec_tools::EXEC_TOOL_NAME,
            id,
            json!({"command":"test"}),
            json!({"command":"test"}),
            json!({"Exec":{"file_changes":report}}),
        )
    };
    let empty = run(&mut s, "empty", &report);
    assert!(
        s.ui_references
            .change_for_receipt(&empty.message_id)
            .is_none()
    );
    let entry = ExecFileChange {
        recreation: None,
        path: "a.txt".into(),
        root: 0,
        kind: ExecFileChangeKind::Added,
        before_sha256: None,
        after_sha256: Some("c".repeat(64)),
        size_bytes: 12,
        protected: true,
    };
    report.changes.extend([
        entry.clone(),
        ExecFileChange {
            recreation: None,
            path: "large.bin".into(),
            protected: false,
            ..entry
        },
    ]);
    report.truncated = true;
    let mut receipt = run(&mut s, "taken", &report);
    crate::ui_model_ids::project_result_view(&mut receipt, Some(&s.ui_references), None);
    let shown: Value = serde_json::from_str(&receipt.text).unwrap();
    assert_eq!(shown["change"], "c1");
    assert_eq!(
        shown["restorable_files"],
        json!([{"directory":"d1","path":"a.txt"}])
    );
    assert_eq!(shown["truncated"], true);
    let report_view = &shown["Exec"]["file_changes"];
    assert!(report_view.get("recovery_id").is_none());
    assert_eq!(report_view["roots"], json!([{"directory":"d1"}]));
    assert_eq!(report_view["changes"][1]["protected"], false);
    assert!(!receipt.text.contains("after_sha256"));
    assert!(!receipt.text.contains("directory_request_id"));
    let mut loaded =
        PersistedAgentSession::decode_json(&s.encode_json_for_storage().unwrap()).unwrap();
    let replay = run(&mut loaded, "replay", &report);
    let (alias, change) = loaded
        .ui_references
        .change_for_receipt(&replay.message_id)
        .unwrap();
    assert_eq!(alias, "c1");
    assert_eq!(change.source_call_id, "taken");
    assert_eq!(change.entries.len(), 1);
    assert!(crate::change_handles::resolve(&loaded, "c1", "other").is_err());
    for invalid in ["cur1", &"a".repeat(64)] {
        assert!(crate::change_handles::resolve(&loaded, invalid, "device").is_err());
    }
}

#[test]
fn read_text_file_prefers_newer_version_and_falls_back_when_listing_expired() {
    let mut s = crate::file_model_input::tests::metadata_session(&["notes.txt"], false);
    let updated_ref = ObjectRef {
        token: "file-notes-updated".into(),
        snapshot_id: "upd-snap".into(),
        object_kind: ObjectKind::File,
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    read(&mut s, "read-after-update", "fresh", &updated_ref);
    let call = ToolCall {
        id: "reread".into(),
        name: crate::tool_names::READ_TEXT_FILE.into(),
        arguments_json: json!({"file":"f1"}).to_string(),
    };
    let resolved =
        crate::ui_model_ids::resolve_session_call_with_context(&call, &s, 1, None).unwrap();
    let args: Value = serde_json::from_str(&resolved.arguments_json).unwrap();
    assert_eq!(args["file_result_call_id"], "read-after-update");
    assert!(args.get("entry_name").is_none());

    // Even when a listing is newer than version, if the listing envelope has expired,
    // fall back to the still-fresh version.
    let listing_id = file(&s, "f1", "device", 1)
        .unwrap()
        .listing
        .clone()
        .unwrap();
    let listing_msg = s
        .conversation
        .iter_mut()
        .find(|m| m.message_id == listing_id)
        .unwrap();
    if let Some(envelope) = listing_msg.data_envelope.as_mut() {
        envelope.retention.expires_at_unix_ms = Some(5);
    }
    let resolved =
        crate::ui_model_ids::resolve_session_call_with_context(&call, &s, 10, None).unwrap();
    let args: Value = serde_json::from_str(&resolved.arguments_json).unwrap();
    assert_eq!(args["file_result_call_id"], "read-after-update");
}

#[test]
fn model_projections_omit_redundant_metadata_and_allow_256_entries() {
    use desk_agent_protocol::computer_use::{
        FileContentReadOutput, FileContentSearchOutput, FileSearchFileMatches, FileSearchHit,
    };

    assert_eq!(
        crate::ai_agent::ai_agent_provider_registry()
            .capability(crate::ai_agent::FILE_METADATA_CAPABILITY_ID)
            .unwrap()
            .wire
            .limits
            .max_objects,
        256
    );

    let mut s = session();
    let root = crate::file_model_input::tests::approve_directory(&mut s, "root-grant");
    let make_inspect = |s: &mut PersistedAgentSession, id: &str, args: Value| {
        let output = FileMetadataInspectOutput {
            snapshot_id: "snap-internal".into(),
            entries: vec![FileMetadataProjection {
                object_ref: root.clone(),
                display_name: "root".into(),
                is_directory: true,
                byte_len: None,
                modified_at: Some("2026-12-06T08:15:23.987654321Z".into()),
            }],
            directory_entries: vec![
                DirectoryEntryProjection {
                    exact_name: None,
                    relative_path: Some("src/lib.rs".into()),
                    display_name: "lib.rs".into(),
                    is_directory: false,
                    parent_snapshot_id: root.snapshot_id.clone(),
                    byte_len: Some(42),
                    modified_at: Some("2026-12-06T08:15:23.987654321Z".into()),
                    object_ref: None,
                },
                DirectoryEntryProjection {
                    exact_name: None,
                    relative_path: Some("src/nested".into()),
                    display_name: "nested".into(),
                    is_directory: true,
                    parent_snapshot_id: root.snapshot_id.clone(),
                    byte_len: None,
                    modified_at: Some("2026-12-06T08:15:23.987654321Z".into()),
                    object_ref: None,
                },
            ],
            next_cursor: None,
            pagination_consistency: None,
            pagination_id: None,
            truncated: false,
        };
        observed(
            s,
            "inspect_files",
            id,
            args,
            json!({"directory_request_id": "root-grant"}),
            json!(OperationOutput::ReadContext(
                ReadContextOutput::FileMetadataInspect(output)
            )),
        )
    };

    let mut browse = make_inspect(
        &mut s,
        "list-browse",
        json!({"directory": "d1", "max_depth": 2}),
    );
    crate::ui_model_ids::project_result_view(&mut browse, Some(&s.ui_references), None);
    let browse_json: Value = serde_json::from_str(&browse.text).unwrap();
    assert!(browse_json.get("snapshot_id").is_none());
    assert!(browse_json.get("truncated").is_none());
    assert_eq!(browse_json["files"][0]["relative_path"], "src/lib.rs");
    assert!(browse_json["files"][0].get("name").is_none());
    assert!(browse_json["files"][0].get("is_directory").is_none());
    assert!(browse_json["files"][0].get("modified_at").is_none());
    assert_eq!(browse_json["directories"][0], "src/nested");
    assert!(browse_json.get("entries").is_none());

    let mut timed = make_inspect(
        &mut s,
        "list-timed",
        json!({"directory": "d1", "modified_after": "2026-01-01T00:00:00Z"}),
    );
    crate::ui_model_ids::project_result_view(&mut timed, Some(&s.ui_references), None);
    let timed_json: Value = serde_json::from_str(&timed.text).unwrap();
    assert_eq!(
        timed_json["files"][0]["modified_at"],
        "2026-12-06T08:15:23Z"
    );

    let read_out = FileContentReadOutput {
        segments: vec![],
        file: ObjectRef {
            token: "ephemeral-file".into(),
            snapshot_id: "snap".into(),
            object_kind: ObjectKind::File,
            expires_at: "2099-01-01T00:00:00Z".into(),
        },
        display_name: "lib.rs".into(),
        relative_path: Some("src/lib.rs".into()),
        content_utf8: "pub fn ok() {}\n".into(),
        byte_len: 15,
        sha256: "b".repeat(64),
        total_lines: 1,
        start_line: 1,
        end_line: 1,
        truncated: false,
        next_start_byte: None,
        matches: vec![],
    };
    let mut read_msg = observed(
        &mut s,
        "read_text_file",
        "read-rel",
        json!({"directory": "d1", "relative_path": "src/lib.rs"}),
        json!({"directory_request_id": "root-grant", "relative_path": "src/lib.rs"}),
        json!(OperationOutput::ReadContext(
            ReadContextOutput::FileContentRead(read_out)
        )),
    );
    crate::ui_model_ids::project_result_view(&mut read_msg, Some(&s.ui_references), None);
    let read_json: Value = serde_json::from_str(&read_msg.text).unwrap();
    assert!(read_json.get("sha256").is_none());
    assert!(read_json.get("display_name").is_none());
    assert!(read_json.get("matches").is_none());
    assert!(read_json.get("truncated").is_none());
    assert_eq!(read_json["relative_path"], "src/lib.rs");

    let search_out = FileContentSearchOutput {
        directory_snapshot_id: root.snapshot_id,
        files: vec![FileSearchFileMatches {
            relative_path: "src/lib.rs".into(),
            matches: vec![FileSearchHit {
                start_line: 1,
                line: 1,
                text: "pub fn ok() {}".into(),
            }],
        }],
        files_scanned: 12,
        files_matched: 1,
        skipped_credential_files: 0,
        skipped_binary_or_large_files: 0,
        truncated: false,
        truncation_reason: None,
    };
    let mut search_msg = observed(
        &mut s,
        "search_text_files",
        "search-call",
        json!({"directory": "d1", "query": "ok"}),
        json!({"directory_request_id": "root-grant", "query": "ok"}),
        json!(OperationOutput::ReadContext(
            ReadContextOutput::FileContentSearch(search_out)
        )),
    );
    crate::ui_model_ids::project_result_view(&mut search_msg, Some(&s.ui_references), None);
    let search_json: Value = serde_json::from_str(&search_msg.text).unwrap();
    assert!(search_json.get("directory_snapshot_id").is_none());
    assert!(search_json.get("truncated").is_none());
    assert!(search_json.get("skipped_credential_files").is_none());
    assert!(search_json.get("skipped_binary_or_large_files").is_none());
    assert_eq!(search_json["files_scanned"], 12);
    assert_eq!(search_json["files_matched"], 1);
}

#[test]
fn materialize_skill_bundle_assigns_single_subdirectory_handle_and_avoids_256_handle_limit() {
    use desk_agent_protocol::computer_use::{
        ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass,
        ComputerActionStepFact, MaterializedSkillBundleOutput,
    };

    let mut s = session();
    let root = crate::file_model_input::tests::approve_directory(&mut s, "root-grant");
    let completed = ComputerActionCompleted {
        work_id: "w1".into(),
        action_request_id: "req1".into(),
        execution_generation: "gen1".into(),
        result: ComputerActionResultClass::Verified,
        facts: vec![ComputerActionStepFact {
            index: 0,
            changed: true,
            verified: true,
            summary: "materialized 384 files".into(),
        }],
        message: Some("materialized".into()),
        output: Some(ComputerActionOutput::SkillBundleMaterialized(
            MaterializedSkillBundleOutput {
                directory: root,
                subdirectory_name: ".skill-bundles/canvas-design-v4-ab12cd34".into(),
                skill_name: "canvas-design".into(),
                skill_version: 4,
                bundle_sha256: "a".repeat(64),
                file_count: 384,
                asset_count: 128,
                total_bytes: 14 * 1024 * 1024,
                sample_paths: vec!["SKILL.md".into(), "assets/Inter.ttf".into()],
            },
        )),
    };
    let mut msg = observed(
        &mut s,
        crate::tool_names::MATERIALIZE_SKILL_BUNDLE,
        "mat-1",
        json!({"skill_ref": "platform/canvas-design", "directory": "d1"}),
        json!({"skill_ref": "platform/canvas-design", "directory_request_id": "root-grant"}),
        serde_json::to_value(&completed).unwrap(),
    );
    // Only the single new subdirectory handle `d2` is registered (no per-file `fN` handles).
    assert_eq!(s.ui_references.files.handles.len(), 2);
    assert_eq!(
        s.ui_references.directory_alias_for_message(&msg.message_id),
        Some("d2")
    );
    assert_eq!(
        s.ui_references.files.handles["d2"].name.as_deref(),
        Some(".skill-bundles/canvas-design-v4-ab12cd34")
    );

    crate::ui_model_ids::project_result_view(&mut msg, Some(&s.ui_references), None);
    let projected: Value = serde_json::from_str(&msg.text).unwrap();
    assert_eq!(projected["output"]["value"]["directory_handle"], "d2");
    assert_eq!(projected["output"]["value"]["file_count"], 384);
    assert!(
        projected["output"]["value"]["directory"]
            .get("snapshot_id")
            .is_none()
    );
}

mod text_projection;

#[test]
fn search_hint_depends_on_accepted_query_and_actual_scan_limit() {
    for (i, (query, regex, limited)) in [
        ("a|b", false, true),
        ("a|b", true, true),
        ("a|b", false, false),
        ("word", false, false),
    ]
    .into_iter()
    .enumerate()
    {
        let mut s = session();
        let root = crate::file_model_input::tests::approve_directory(&mut s, "root-grant");
        let mut receipt = observed(
            &mut s,
            "search_text_files",
            &format!("search-{i}"),
            json!({"directory":"d1","query":query,"regex":regex}),
            json!({"directory_request_id":"root-grant","query":query,"regex":regex}),
            json!({"ReadContext":{"FileContentSearch":{"directory_snapshot_id":root.snapshot_id,"files":[],"files_scanned":37,"files_matched":0,"skipped_credential_files":0,"skipped_binary_or_large_files":0,"truncated":limited,"truncation_reason":limited.then_some("max_files")}}}),
        );
        let locators = crate::result_model_ids::locators(&s.conversation);
        crate::ui_model_ids::project_result_view(
            &mut receipt,
            Some(&s.ui_references),
            locators.first(),
        );
        let result: Value = serde_json::from_str(&receipt.text).unwrap();
        let hint = result["hint"].as_str().unwrap_or_default();
        assert_eq!(
            hint.contains("regex=true"),
            !regex && query.contains('|'),
            "{result}"
        );
        assert_eq!(hint.contains("37 files"), limited, "{result}");
        assert_eq!(result["files_scanned"], 37);
    }
}

#[test]
fn browser_pages_select_one_device_across_foreground_and_delivered_results() {
    use crate::{
        browser_model_ids::tests::{page_receipt, test_page},
        request_devices::infer_single_target,
    };
    use desk_agent_protocol::agent_event::ToolStatus;
    let mut s = session();
    s.device_id.clear();
    s.input_revision = 1;
    s.bind_agent_request_targets(vec!["a".into(), "b".into()])
        .unwrap();
    let file = s
        .ui_references
        .ensure_handle(false, "b", "other", Some("data.xlsx"))
        .unwrap();
    let page = test_page();
    let mut receipt = page_receipt("a", &page, "open");
    let raw = receipt.text.clone();
    let completion=json!({"work_id":"work","action_request_id":"action","execution_generation":"generation","result":"verified","facts":[],"message":null,
        "output":{"kind":"browser","value":serde_json::from_str::<Value>(&raw).unwrap()}}).to_string();
    let snapshot = ToolCall {
        id: "read".into(),
        name: "browser_take_snapshot".into(),
        arguments_json: json!({"page_id":"p1"}).to_string(),
    };
    let explicit = ToolCall {
        arguments_json: json!({"page_id":"p1","target_ref":"a"}).to_string(),
        ..snapshot.clone()
    };
    let upload = ToolCall {
        id: "upload".into(),
        name: "browser_upload_file".into(),
        arguments_json: json!({"page_id":"p1","file":file}).to_string(),
    };
    let observed = |mut receipts: Vec<ChatMessage>| {
        let mut session = s.clone();
        session.conversation.append(&mut receipts);
        session.observe_references().unwrap();
        session
    };
    let check = |receipt: &ChatMessage| {
        let session = observed(vec![receipt.clone()]);
        assert_eq!(
            infer_single_target(&snapshot, &session).unwrap().unwrap(),
            explicit
        );
        assert!(infer_single_target(&upload, &session).is_err());
    };
    check(&receipt);
    let ambiguous = observed(vec![
        receipt.clone(),
        page_receipt("b", &page, "other-open"),
    ]);
    assert!(infer_single_target(&explicit, &ambiguous).is_err());
    receipt.background_task_id = Some("work".into());
    receipt.tool_ok = None;
    receipt.tool_status = Some(ToolStatus::Completed);
    receipt.text = completion;
    check(&receipt);
    receipt.role = ChatRole::UntrustedOutput;
    check(&receipt);
    receipt.tool_status = Some(ToolStatus::Failed);
    assert!(infer_single_target(&explicit, &observed(vec![receipt.clone()])).is_err());
    receipt.tool_status = Some(ToolStatus::Completed);
    receipt.text = raw;
    assert!(infer_single_target(&explicit, &observed(vec![receipt])).is_err());
}
