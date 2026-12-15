use super::*;
use crate::{
    file_scope::{DirectoryConsentSource, DirectoryProposal},
    session::AgentSessionSurface,
};
use desk_agent_protocol::{
    AgentScope,
    capability_provider::ProductSurface,
    computer_use::{DirectoryEntryProjection, FileMetadataInspectOutput, FileMetadataProjection},
    data_lineage::DestinationIdentity,
};

const NOW: u64 = 1000;

pub(crate) fn approve_directory(session: &mut PersistedAgentSession, id: &str) -> ObjectRef {
    let root = ObjectRef {
        token: format!("root-{id}"),
        snapshot_id: format!("snapshot-{id}"),
        object_kind: ObjectKind::Directory,
        expires_at: String::new(),
    };
    let subject = session
        .file_scope_subject(
            &session.actor_id,
            &session.device_id,
            &session.conversation_id,
        )
        .unwrap();
    let revision = session.file_scope.revision();
    session
        .file_scope
        .propose(
            &subject,
            revision,
            DirectoryProposal {
                source_directory_handle: None,
                request_id: id.into(),
                requested_path: format!("/private/tmp/{id}"),
                canonical_path: format!("/private/tmp/{id}"),
                purpose: "Requested files".into(),
                source: DirectoryConsentSource::ModelProposal,
                directory: root.clone(),
            },
            1,
        )
        .unwrap();
    session
        .file_scope
        .decide(&subject, revision + 1, id, true, 1)
        .unwrap();
    root
}

fn session() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "conversation",
        "owner",
        "device",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-10-15T00:00:00Z",
    );
    session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
    session.input_revision = 1;
    session.focus_epoch.input_revision = 1;
    session.conversation.push(
        crate::model_message_labels::model_bound_user_message(
            "owner".into(),
            "Read or create the requested file".into(),
            DestinationIdentity::Model {
                connection_id: "test".into(),
                connection_revision: 1,
                model_id: "test".into(),
                profile_revision: 1,
            },
        )
        .unwrap(),
    );
    approve_directory(&mut session, "directory");
    session
}

fn call(name: &str, value: Value) -> ToolCall {
    ToolCall {
        id: "call".into(),
        name: name.into(),
        arguments_json: value.to_string(),
    }
}

pub(crate) fn metadata_session(files: &[&str], truncated: bool) -> PersistedAgentSession {
    let mut session = session();
    let root = session.file_scope.records()[0].proposal.directory.clone();
    let output = FileMetadataInspectOutput {
        snapshot_id: "listing".into(),
        entries: vec![FileMetadataProjection {
            object_ref: root.clone(),
            display_name: "directory".into(),
            is_directory: true,
            byte_len: None,
            modified_at: None,
        }],
        directory_entries: files
            .iter()
            .map(|name| DirectoryEntryProjection {
                exact_name: Some((*name).into()),
                relative_path: None,
                object_ref: Some(ObjectRef {
                    token: format!("file-{name}"),
                    snapshot_id: "file-version".into(),
                    object_kind: ObjectKind::File,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                }),
                parent_snapshot_id: root.snapshot_id.clone(),
                display_name: (*name).into(),
                is_directory: false,
                byte_len: Some(3),
                modified_at: None,
            })
            .collect(),
        truncated,
        pagination_id: None,
        pagination_consistency: None,
        next_cursor: None,
    };
    // The original model omitted the directory; the authenticated output retains it.
    session.conversation = crate::result_model_ids::tests::evidence(
        "inspect_files",
        "metadata-call",
        json!({}),
        json!(OperationOutput::ReadContext(
            ReadContextOutput::FileMetadataInspect(output)
        )),
    );
    session.conversation[2]
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some("device:metadata-call".into());
    let mut listed = call("inspect_files", json!({"directory_request_id":"directory"}));
    listed.id = "metadata-call".into();
    crate::file_handles::remember_call(&mut session, &listed, &listed);
    session
        .ui_references
        .observe_file_history(&session.conversation, &session.file_scope)
        .unwrap();
    session
}

#[test]
fn source_types_are_restored_from_verified_results_and_hidden_in_all_views() {
    let session = metadata_session(&["notes.txt"], false);
    for tool in [
        "inspect_document_file",
        "inspect_spreadsheets",
        "preview_document",
        "convert_document",
    ] {
        let mut input = if tool == "convert_document" {
            json!({"output_name":"notes.pdf","conversion":{"kind":"text_to_pdf"}})
        } else {
            json!({})
        };
        if crate::provider_preflight::text_file::selection::multiple(tool) {
            input["sources"] = json!([{"file":"f1"}]);
        } else {
            input["source"] = json!({"file":"f1"});
        }
        let original = call(tool, input.clone());
        let frozen =
            crate::ui_model_ids::resolve_session_call_with_context(&original, &session, NOW, None)
                .unwrap();
        let value: Value = serde_json::from_str(&frozen.arguments_json).unwrap();
        let selector = value.get("source").unwrap_or(&value["sources"][0]);
        assert_eq!(selector["kind"], "directory_entry");
        assert_eq!(selector["entry_name"], "notes.txt");
        assert_eq!(selector["file_result_call_id"], "metadata-call");
        assert!(
            crate::ui_model_ids::same_call_input_with_references(
                tool,
                &original.arguments_json,
                &frozen.arguments_json,
                Some(&session.ui_references),
                &crate::result_model_ids::locators(&session.conversation)
            ),
            "{tool}: {}",
            frozen.arguments_json
        );
    }
}

#[test]
fn incomplete_or_ambiguous_directory_results_require_the_selected_file_handle() {
    let session = metadata_session(&["a.txt", "b.txt"], true);
    for args in [
        json!({}),
        json!({"file":"d1"}),
        json!({"file_result_call_id":"receipt","entry_name":"b.txt"}),
    ] {
        assert!(
            crate::ui_model_ids::resolve_session_call_with_context(
                &call("read_text_file", args),
                &session,
                NOW,
                None
            )
            .is_err()
        );
    }
    let selected = crate::ui_model_ids::resolve_session_call_with_context(
        &call("read_text_file", json!({"file":"f2"})),
        &session,
        NOW,
        None,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&selected.arguments_json).unwrap()["entry_name"],
        "b.txt"
    );
    assert!(
        crate::ui_model_ids::resolve_session_call_with_context(
            &call("delete_text_file", json!({"file":"f2"})),
            &session,
            NOW,
            None
        )
        .is_err()
    );
}

#[test]
fn directory_and_created_content_freeze_before_human_or_ai_review() {
    let mut session = session();
    let original = call(
        "create_text_file",
        json!({"file_name":"notes.txt","content_utf8":""}),
    );
    let frozen =
        crate::ui_model_ids::resolve_session_call_with_context(&original, &session, NOW, None)
            .unwrap();
    let value: Value = serde_json::from_str(&frozen.arguments_json).unwrap();
    assert_eq!(value["directory_request_id"], "directory");
    assert_eq!(value["content_utf8"], "");
    let registry = crate::ai_agent::ai_agent_provider_registry();
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let before = crate::provider_preflight::ArtifactCallPreflight::from_session(
            &registry, surface, &session, &frozen, NOW,
        )
        .unwrap();
        approve_directory(
            &mut session,
            if surface == ProductSurface::OssPersonalOwner {
                "second"
            } else {
                "third"
            },
        );
        let after = crate::provider_preflight::ArtifactCallPreflight::from_session(
            &registry, surface, &session, &frozen, NOW,
        )
        .unwrap();
        assert_eq!(before.canonical_input_json(), after.canonical_input_json());
        assert_eq!(before.target(), after.target());
        assert!(
            crate::ui_model_ids::resolve_session_call_with_context(&original, &session, NOW, None)
                .is_err()
        );
    }
    let mut changed = value;
    changed["content_utf8"] = json!("different");
    assert!(!crate::ui_model_ids::same_call_input(
        "create_text_file",
        &original.arguments_json,
        &changed.to_string()
    ));
    let subject = session
        .file_scope_subject("owner", "device", "conversation")
        .unwrap();
    session
        .file_scope
        .revoke(&subject, session.file_scope.revision(), "directory")
        .unwrap();
    assert!(
        crate::provider_preflight::ArtifactCallPreflight::from_session(
            &registry,
            ProductSurface::OssPersonalOwner,
            &session,
            &frozen,
            NOW
        )
        .is_err()
    );
}

#[test]
fn missing_creation_business_fields_are_explained_before_permission_creation() {
    let session = session();
    for input in [
        json!({"file_name":"notes.txt"}),
        json!({"content_utf8":"text"}),
    ] {
        let error = crate::ui_model_ids::resolve_session_call_with_context(
            &call("create_text_file", input.clone()),
            &session,
            NOW,
            None,
        )
        .unwrap_err();
        assert!(error.message.contains(if input.get("file_name").is_some() {
            "content_utf8"
        } else {
            "file_name"
        }));
    }
}

#[test]
fn metadata_root_is_recovered_from_original_result_after_more_directories_are_approved() {
    let mut session = metadata_session(&["notes.txt"], false);
    let original = call("read_text_file", json!({"file":"f1"}));
    let frozen =
        crate::ui_model_ids::resolve_session_call_with_context(&original, &session, NOW, None)
            .unwrap();
    approve_directory(&mut session, "second");
    let conversion = call(
        "convert_document",
        json!({"source":{"file":"f1"},"output_name":"notes.pdf","conversion":{"kind":"text_to_pdf"}}),
    );
    let converted =
        crate::ui_model_ids::resolve_session_call_with_context(&conversion, &session, NOW, None)
            .unwrap();
    let converted: Value = serde_json::from_str(&converted.arguments_json).unwrap();
    assert_eq!(converted["directory_request_id"], "directory");
    let [destination] = session.conversation[0]
        .data_envelope
        .as_ref()
        .unwrap()
        .allowed_destinations
        .as_slice()
    else {
        panic!();
    };
    let read = crate::provider_preflight::text_file::ResultFileRead::build(
        &session,
        &frozen,
        destination,
        NOW,
    )
    .unwrap();
    assert_eq!(read.reference().token, "file-notes.txt");
    let subject = session
        .file_scope_subject("owner", "device", "conversation")
        .unwrap();
    session
        .file_scope
        .revoke(&subject, session.file_scope.revision(), "directory")
        .unwrap();
    assert!(
        crate::provider_preflight::text_file::ResultFileRead::build(
            &session,
            &frozen,
            destination,
            NOW
        )
        .is_err()
    );
    assert!(
        crate::ui_model_ids::resolve_session_call_with_context(&conversion, &session, NOW, None)
            .is_err()
    );
}

#[test]
fn file_reads_require_explicit_file_sources_before_approval() {
    let session = session();
    for tool in [
        "read_text_file",
        "inspect_spreadsheets",
        "inspect_document_file",
    ] {
        assert!(
            crate::provider_preflight::text_file::validate_read_permission_input(
                &session,
                tool,
                Some("{}"),
                NOW
            )
            .is_err(),
            "{tool}"
        );
    }
}

#[test]
fn model_schemas_and_prompt_do_not_expose_source_type_metadata() {
    let prompt = crate::ai_agent::build_ai_agent_system_message(Some("zh-CN"));
    assert!(!prompt.text.contains("kind=directory_entry"));
    assert!(!prompt.text.contains("kind=artifact_result"));
    for mut tool in crate::ai_agent::ai_agent_provider_registry().registered_tools() {
        let legacy = [
            "file_result_call_id",
            "file_version_id",
            "artifact_result_id",
            "entry_name",
            "directory_request_id",
        ];
        let files = crate::file_model_input::uses_handles(&tool.spec.name);
        if files {
            for field in legacy {
                assert!(
                    !tool.spec.description.contains(field),
                    "{} native description contains {field}",
                    tool.spec.name
                );
            }
        }
        crate::ui_model_ids::project_tool(&mut tool.spec);
        if files {
            let shown = serde_json::to_string(&tool.spec).unwrap();
            for field in legacy {
                assert!(
                    !shown.contains(field),
                    "{} model descriptor contains {field}",
                    tool.spec.name
                );
            }
        }
        if crate::provider_preflight::text_file::selection::supports(&tool.spec.name) {
            let projected = tool.spec.clone();
            crate::ui_model_ids::project_tool(&mut tool.spec);
            assert_eq!(
                tool.spec, projected,
                "{} projection must be stable",
                tool.spec.name
            );
            let schema = &tool.spec.parameters_schema;
            let selector =
                if crate::provider_preflight::text_file::selection::multiple(&tool.spec.name) {
                    &schema["properties"]["sources"]["items"]
                } else {
                    &schema["properties"]["source"]
                };
            assert!(selector["properties"].get("kind").is_none());
            assert_eq!(selector["required"], json!(["file"]));
            assert!(!tool.spec.description.contains("kind="));
        }
    }
}

#[test]
fn office_freezes_binary_creation_or_a_separately_authorized_directory_entry() {
    use desk_agent_protocol::computer_use::{
        ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass,
        CreatedFileArtifactOutput,
    };
    use desk_agent_protocol::data_lineage::ContentRef;
    let mut session = metadata_session(&["report.xlsx"], false);
    let media = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
    let artifact = CreatedFileArtifactOutput {
        file: ObjectRef {
            token: "original-workbook".into(),
            snapshot_id: "created".into(),
            object_kind: ObjectKind::File,
            expires_at: "2099-01-01T00:00:00Z".into(),
        },
        file_name: "report.xlsx".into(),
        media_type: media.into(),
        size_bytes: 7,
        digest_sha256: "a".repeat(64),
        content: ContentRef::Artifact {
            artifact_id: "original-workbook".into(),
            sha256: "a".repeat(64),
            size_bytes: 7,
            media_type: media.into(),
        },
    };
    let output = ComputerActionCompleted {
        work_id: "work".into(),
        action_request_id: "create".into(),
        execution_generation: "1".into(),
        result: ComputerActionResultClass::Verified,
        facts: vec![],
        message: None,
        output: Some(ComputerActionOutput::FileArtifact(artifact.clone())),
    };
    let mut messages = crate::result_model_ids::tests::evidence(
        "create_workbook",
        "create",
        json!({"directory_request_id":"directory"}),
        json!(output),
    );
    messages[2].message_id = "workbook".into();
    messages[2]
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some("device:create".into());
    let mut create = call(
        "create_workbook",
        json!({"directory_request_id":"directory"}),
    );
    create.id = "create".into();
    crate::file_handles::remember_call(&mut session, &create, &create);
    session.conversation.extend(messages.drain(1..));
    session
        .ui_references
        .observe_file_history(&session.conversation, &session.file_scope)
        .unwrap();
    let selection = call("inspect_spreadsheets", json!({"sources":[{"file":"f1"}]}));
    let freeze = |s: &PersistedAgentSession| {
        crate::ui_model_ids::resolve_session_call_with_context(&selection, s, NOW, None).unwrap()
    };
    let dest = session.conversation[0]
        .data_envelope
        .as_ref()
        .unwrap()
        .allowed_destinations[0]
        .clone();
    let read = |s: &PersistedAgentSession, c: &ToolCall| {
        crate::provider_preflight::text_file::ResultFileRead::build(s, c, &dest, NOW)
    };
    let original = freeze(&session);
    let mut resumed = session.clone();
    crate::file_handles::remember_call(&mut resumed, &selection, &original);
    let mut changed = selection.clone();
    changed.arguments_json = json!({"sources":[{"file":"f1"},{"file":"f1"}]}).to_string();
    assert!(
        crate::ui_model_ids::resolve_session_call_with_context(&changed, &resumed, NOW, None)
            .is_err()
    );
    assert_eq!(
        read(&session, &original).unwrap().reference(),
        &artifact.file
    );
    assert!(
        crate::ui_model_ids::resolve_session_call_with_context(
            &call("delete_text_file", json!({"file":"f1"})),
            &session,
            NOW,
            None
        )
        .is_err()
    );
    session
        .conversation
        .last_mut()
        .unwrap()
        .data_envelope
        .as_mut()
        .unwrap()
        .retention
        .expires_at_unix_ms = Some(NOW);
    resumed
        .conversation
        .last_mut()
        .unwrap()
        .data_envelope
        .as_mut()
        .unwrap()
        .retention
        .expires_at_unix_ms = Some(NOW);
    assert!(
        crate::ui_model_ids::resolve_session_call_with_context(&selection, &resumed, NOW, None)
            .is_err()
    );
    assert!(read(&session, &original).is_err());
    let listing = freeze(&session);
    assert_eq!(
        read(&session, &listing).unwrap().reference().token,
        "file-report.xlsx"
    );
    assert!(
        crate::file_model_input::expand_handles(
            "browser_upload_file",
            &mut json!({"file":"f1"}),
            &session,
            "device",
            "upload",
            NOW
        )
        .is_err()
    );
}

#[test]
fn browser_upload_expands_created_and_approved_listing_files_up_to_16_mib() {
    let mut session = crate::file_model_input::tests::metadata_session(
        &["approved.pdf", "empty.txt", "oversized.bin"],
        false,
    );
    // Adjust directory entry byte lengths so approved.pdf is 16 MiB and oversized.bin is 16 MiB + 1.
    for msg in &mut session.conversation {
        if let Ok(mut out) = serde_json::from_str::<OperationOutput>(&msg.text)
            && let OperationOutput::ReadContext(ReadContextOutput::FileMetadataInspect(
                ref mut inspect,
            )) = out
        {
            for entry in &mut inspect.directory_entries {
                match entry.exact_name.as_deref() {
                    Some("approved.pdf") => {
                        entry.byte_len =
                            Some(desk_agent_protocol::browser_control::MAX_BROWSER_FILE_BYTES);
                    }
                    Some("empty.txt") => entry.byte_len = Some(0),
                    Some("oversized.bin") => {
                        entry.byte_len =
                            Some(desk_agent_protocol::browser_control::MAX_BROWSER_FILE_BYTES + 1);
                    }
                    _ => {}
                }
            }
            msg.text = serde_json::to_string(&out).unwrap();
        }
    }
    session
        .ui_references
        .observe_file_history(&session.conversation, &session.file_scope)
        .unwrap();

    // Created artifact also expands cleanly.
    let created_digest = "d".repeat(64);
    let created_artifact = desk_agent_protocol::computer_use::CreatedFileArtifactOutput {
        file: ObjectRef {
            token: "created-file".into(),
            snapshot_id: "created-snap".into(),
            object_kind: ObjectKind::File,
            expires_at: "2099-01-01T00:00:00Z".into(),
        },
        file_name: "summary.txt".into(),
        media_type: "text/plain; charset=utf-8".into(),
        size_bytes: 42,
        digest_sha256: created_digest.clone(),
        content: desk_agent_protocol::data_lineage::ContentRef::Artifact {
            artifact_id: "created-file".into(),
            sha256: created_digest.clone(),
            size_bytes: 42,
            media_type: "text/plain; charset=utf-8".into(),
        },
    };
    let completed = desk_agent_protocol::computer_use::ComputerActionCompleted {
        work_id: "w".into(),
        action_request_id: "create-upload".into(),
        execution_generation: "g".into(),
        result: desk_agent_protocol::computer_use::ComputerActionResultClass::Verified,
        facts: vec![],
        message: None,
        output: Some(
            desk_agent_protocol::computer_use::ComputerActionOutput::TextCreate(
                desk_agent_protocol::computer_use::TextCreateOutput {
                    recovery: desk_agent_protocol::computer_use::FileRecoveryDescriptor {
                        recovery_id: "e".repeat(64),
                        created_at_unix_ms: 1,
                        expires_at_unix_ms: 2,
                        cleanup_pending: false,
                    },
                    artifact: Some(created_artifact),
                },
            ),
        ),
    };
    let mut created_hist = crate::result_model_ids::tests::evidence(
        "create_text_file",
        "create-upload",
        json!({"directory_request_id":"directory"}),
        json!(completed),
    );
    created_hist[2].message_id = "created-upload-receipt".into();
    created_hist[2]
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some("device:create-upload".into());
    let creation_call = call(
        "create_text_file",
        json!({"directory_request_id":"directory"}),
    );
    let mut creation_call = creation_call;
    creation_call.id = "create-upload".into();
    crate::file_handles::remember_call(&mut session, &creation_call, &creation_call);
    session.conversation.extend(created_hist.drain(1..));
    session
        .ui_references
        .observe_file_history(&session.conversation, &session.file_scope)
        .unwrap();

    // f1/f2/f3 are approved.pdf, empty.txt, oversized.bin; f4 is summary.txt.
    let listing_message_id = session.conversation[2].message_id.clone();
    let approved_alias = session
        .ui_references
        .file_alias_for_message(&listing_message_id, Some("approved.pdf"))
        .unwrap()
        .to_string();
    let empty_alias = session
        .ui_references
        .file_alias_for_message(&listing_message_id, Some("empty.txt"))
        .unwrap()
        .to_string();
    let oversized_alias = session
        .ui_references
        .file_alias_for_message(&listing_message_id, Some("oversized.bin"))
        .unwrap()
        .to_string();
    let created_alias = session
        .ui_references
        .file_alias_for_message("created-upload-receipt", Some("summary.txt"))
        .unwrap()
        .to_string();

    // Approved directory file <= 16 MiB expands and round-trips through project_handles.
    let mut expanded_listing = json!({"file": approved_alias});
    crate::file_model_input::expand_handles(
        "browser_upload_file",
        &mut expanded_listing,
        &session,
        "device",
        "upload-listing",
        NOW,
    )
    .unwrap();
    assert_eq!(expanded_listing["file_name"], "approved.pdf");
    assert_eq!(expanded_listing["media_type"], "application/pdf");
    assert_eq!(
        expanded_listing["size_bytes"],
        desk_agent_protocol::browser_control::MAX_BROWSER_FILE_BYTES
    );
    assert!(expanded_listing["digest_sha256"].is_null());
    let mut projected = expanded_listing.clone();
    crate::file_model_input::project_handles(
        "browser_upload_file",
        &mut projected,
        Some(&session.ui_references),
    );
    assert_eq!(projected, json!({"file": approved_alias}));

    // Created artifact expands with digest_sha256 and round-trips through project_handles.
    let mut expanded_created = json!({"file": created_alias});
    crate::file_model_input::expand_handles(
        "browser_upload_file",
        &mut expanded_created,
        &session,
        "device",
        "upload-created",
        NOW,
    )
    .unwrap();
    assert_eq!(expanded_created["file_name"], "summary.txt");
    assert_eq!(expanded_created["digest_sha256"], created_digest);
    let mut projected_created = expanded_created.clone();
    crate::file_model_input::project_handles(
        "browser_upload_file",
        &mut projected_created,
        Some(&session.ui_references),
    );
    assert_eq!(projected_created, json!({"file": created_alias}));

    // Reject 0-byte and >16 MiB directory files.
    assert!(
        crate::file_model_input::expand_handles(
            "browser_upload_file",
            &mut json!({"file": empty_alias}),
            &session,
            "device",
            "upload-empty",
            NOW,
        )
        .is_err()
    );
    assert!(
        crate::file_model_input::expand_handles(
            "browser_upload_file",
            &mut json!({"file": oversized_alias}),
            &session,
            "device",
            "upload-oversized",
            NOW,
        )
        .is_err()
    );

    // Revoking directory blocks upload expansion for directory files.
    let subject = session
        .file_scope_subject(&session.actor_id, "device", &session.conversation_id)
        .unwrap();
    let rev = session.file_scope.revision();
    session
        .file_scope
        .revoke(&subject, rev, "directory")
        .unwrap();
    assert!(
        crate::file_model_input::expand_handles(
            "browser_upload_file",
            &mut json!({"file": approved_alias}),
            &session,
            "device",
            "upload-revoked",
            NOW,
        )
        .is_err()
    );
}

#[test]
fn directory_read_authority_covers_tree_reads_and_blocks_revoked_and_nested_mutations() {
    use desk_agent_protocol::capability_grant::DirectoryConsentAuthority;

    let mut session = crate::file_handles::tests::session();
    let dir = approve_directory(&mut session, "dir-1");
    let subject = session
        .file_scope_subject(&session.actor_id, "device", &session.conversation_id)
        .unwrap();
    if let Some(rec) = session
        .file_scope
        .records_mut()
        .iter_mut()
        .find(|r| r.proposal.request_id == "dir-1")
    {
        rec.decision = Some(crate::directory_review::DirectoryDecision {
            source: crate::dynamic_run::PermissionDecisionSource::UserDecision,
            reason: "approved".into(),
            candidate_id: None,
        });
    }
    assert_eq!(
        crate::file_model_input::directory_read_authority(
            &session,
            "device",
            &call(
                "search_text_files",
                json!({"directory_request_id":"dir-1","query":"needle"})
            ),
            NOW,
        )
        .unwrap()
        .unwrap()
        .consent_source,
        DirectoryConsentAuthority::UserDecision
    );

    // Propose and approve a second directory via AI approval.
    session
        .file_scope
        .propose(
            &subject,
            session.file_scope.revision(),
            crate::file_scope::DirectoryProposal {
                source_directory_handle: None,
                request_id: "dir-ai".into(),
                requested_path: "/ai".into(),
                canonical_path: "/ai".into(),
                purpose: "Inspect logs".into(),
                source: crate::file_scope::DirectoryConsentSource::ModelProposal,
                directory: ObjectRef {
                    token: "dir-token-ai".into(),
                    snapshot_id: "dir-snap-ai".into(),
                    object_kind: ObjectKind::Directory,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                },
            },
            NOW,
        )
        .unwrap();
    session
        .file_scope
        .decide(&subject, session.file_scope.revision(), "dir-ai", true, NOW)
        .unwrap();
    if let Some(rec) = session
        .file_scope
        .records_mut()
        .iter_mut()
        .find(|r| r.proposal.request_id == "dir-ai")
    {
        rec.decision = Some(crate::directory_review::DirectoryDecision {
            source: crate::dynamic_run::PermissionDecisionSource::AutomaticReview {
                delegation_id: "del-1".into(),
                delegation_revision: 1,
                reviews: vec![],
                failures: vec![],
                goal_binding: None,
            },
            reason: "ok".into(),
            candidate_id: Some("cand-1".into()),
        });
    }
    assert_eq!(
        crate::file_model_input::directory_read_authority(
            &session,
            "device",
            &call(
                "read_text_file",
                json!({"directory_request_id":"dir-ai","relative_path":"logs/app.log"})
            ),
            NOW,
        )
        .unwrap()
        .unwrap()
        .consent_source,
        DirectoryConsentAuthority::AiApproval
    );

    // Multi-hop listing -> read_text_file { file_result_call_id, entry_name } -> paging read_text_file { file_result_call_id }
    let list_msg = crate::file_handles::tests::list(&mut session, "list-call", &dir, "dir-1");
    session.conversation.push(list_msg);
    session.observe_references().unwrap();
    let first_read_call = call(
        "read_text_file",
        json!({"file_result_call_id": "list-call", "entry_name": "notes.txt"}),
    );
    assert_eq!(
        crate::file_model_input::directory_read_authority(
            &session,
            "device",
            &first_read_call,
            NOW
        )
        .unwrap()
        .unwrap()
        .directory_request_id,
        "dir-1"
    );

    // ContextAttachment reads have no directory_read_authority (returns Ok(None)).
    let attach_call = call(
        "read_text_file",
        json!({"file_result_call_id": "attachment-only"}),
    );
    assert_eq!(
        crate::file_model_input::directory_read_authority(&session, "device", &attach_call, NOW)
            .unwrap(),
        None
    );

    // expand_handles enforces XOR between file and directory+relative_path.
    session.observe_references().unwrap();
    let mut mixed = json!({"file":"f1","directory":"d1","relative_path":"notes.txt"});
    assert!(
        crate::file_model_input::expand_handles(
            "read_text_file",
            &mut mixed,
            &session,
            "device",
            "c1",
            NOW,
        )
        .is_err()
    );
    let mut dir_only = json!({"directory":"d1"});
    assert!(
        crate::file_model_input::expand_handles(
            "read_text_file",
            &mut dir_only,
            &session,
            "device",
            "c1",
            NOW,
        )
        .is_err()
    );
    let mut rel_ok = json!({"directory":"d1","relative_path":"src/main.rs"});
    crate::file_model_input::expand_handles(
        "read_text_file",
        &mut rel_ok,
        &session,
        "device",
        "c1",
        NOW,
    )
    .unwrap();
    assert_eq!(rel_ok["directory_request_id"], "dir-1");
    assert_eq!(rel_ok["relative_path"], "src/main.rs");

    // Nested path on mutations is rejected.
    let mut update_nested = json!({"directory":"d1","relative_path":"sub/a.txt","change":{"kind":"write","content_utf8":"x"}});
    assert!(
        crate::file_model_input::expand_handles(
            "update_text_file",
            &mut update_nested,
            &session,
            "device",
            "c2",
            NOW,
        )
        .is_err()
    );
    let create_nested = json!({"directory":"d1","file_name":"sub/a.txt","content_utf8":"x"});
    assert!(crate::model_input::validate_format("create_text_file", &create_nested).is_err());

    // Revoking directory blocks directory_read_authority with PermissionDenied.
    session
        .file_scope
        .revoke(&subject, session.file_scope.revision(), "dir-1")
        .unwrap();
    let revoked_err = crate::file_model_input::directory_read_authority(
        &session,
        "device",
        &call("inspect_files", json!({"directory_request_id":"dir-1"})),
        NOW,
    )
    .unwrap_err();
    assert_eq!(revoked_err.kind, AgentErrorKind::PermissionDenied);
}

fn assert_no_null_required(tool: &str, value: &Value) {
    match value {
        Value::Object(map) => {
            if let Some(required) = map.get("required") {
                let array = required.as_array().unwrap_or_else(|| {
                    panic!("{tool}: 'required' must be an array, found {required}")
                });
                assert!(
                    array
                        .iter()
                        .all(|entry| entry.as_str().is_some_and(|s| !s.is_empty())),
                    "{tool}: 'required' entries must be non-empty strings: {array:?}"
                );
            }
            for child in map.values() {
                assert_no_null_required(tool, child);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_null_required(tool, item);
            }
        }
        _ => {}
    }
}

#[test]
fn all_projected_tool_schemas_never_emit_null_required_arrays() {
    let mut registry = crate::ai_agent::ai_agent_provider_registry().registered_tools();
    // Also exercise all file mutation tool specs exposed to agent loops.
    for extra in crate::provider_preflight::text_file::registered_tools() {
        if !registry.iter().any(|tool| tool.name() == extra.name()) {
            registry.push(extra);
        }
    }
    for mut registered in registry {
        crate::ui_model_ids::project_tool(&mut registered.spec);
        crate::ui_model_ids::strip_server_keywords(&mut registered.spec.parameters_schema);
        assert_no_null_required(registered.name(), &registered.spec.parameters_schema);

        if registered.name() == "read_text_file" {
            let schema = &registered.spec.parameters_schema;
            assert!(
                schema.get("required").is_none(),
                "read_text_file must not serialize required: null: {schema}"
            );
            assert!(schema["properties"].get("file").is_some());
            assert!(schema["properties"].get("directory").is_some());
            assert!(schema["properties"].get("relative_path").is_some());
        }
    }
}
