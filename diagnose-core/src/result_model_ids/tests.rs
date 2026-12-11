use super::*;
use crate::{chat::ToolCall, session::PersistedAgentSession};
use desk_agent_protocol::{
    AgentScope,
    computer_use::{FileContentReadOutput, ObjectKind, ObjectRef},
    data_lineage::{ContentRef, DestinationIdentity},
};

pub(crate) fn evidence(tool: &str, id: &str, arguments: Value, result: Value) -> Vec<ChatMessage> {
    let owner = crate::model_message_labels::model_bound_user_message(
        "owner".into(),
        "Requested operation".into(),
        DestinationIdentity::Model {
            connection_id: "test".into(),
            connection_revision: 1,
            model_id: "test".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    let text = result.to_string();
    let mut receipt = ChatMessage::tool_result("receipt", id, &text);
    receipt.data_envelope = crate::model_message_labels::named_envelope(
        &crate::model_content::ModelContent::builder()
            .unverified(&crate::model_content::Unverified::new(&text))
            .build(),
        owner.data_envelope.as_ref(),
        id,
        tool,
        false,
    )
    .unwrap();
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let descriptor = registry.capability_for_tool(tool).unwrap();
    receipt
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_provider_id = registry
        .provider_for_capability(&descriptor.wire.capability_id)
        .unwrap()
        .wire
        .provider_id
        .clone();
    vec![
        owner,
        ChatMessage::agent_tool_calls(
            "source",
            "",
            vec![ToolCallRef {
                id: id.into(),
                name: tool.into(),
                arguments_json: arguments.to_string(),
            }],
        ),
        receipt,
    ]
}

fn same_input(tool: &str, original: &str, resolved: &str, history: &[ChatMessage]) -> bool {
    crate::ui_model_ids::same_call_input_with_references(
        tool,
        original,
        resolved,
        None,
        &locators(history),
    )
}

fn read_history() -> Vec<ChatMessage> {
    let read = FileContentReadOutput {
        file: ObjectRef {
            token: "file".into(),
            snapshot_id: "read-snapshot".into(),
            object_kind: ObjectKind::File,
            expires_at: "2099-01-01T00:00:00Z".into(),
        },
        relative_path: None,
        display_name: "notes.txt".into(),
        content_utf8: "old".into(),
        byte_len: 3,
        sha256: format!("{:x}", Sha256::digest(b"old")),
        total_lines: 1,
        start_line: 1,
        end_line: 1,
        truncated: false,
        next_start_byte: None,
        matches: vec![],
    };
    evidence(
        "read_text_file",
        "provider-call-long",
        json!({}),
        json!(desk_agent_protocol::OperationOutput::ReadContext(
            desk_agent_protocol::ReadContextOutput::FileContentRead(read)
        )),
    )
}

#[test]
fn file_version_recovers_exact_hash_and_approval_input() {
    let mut session = crate::file_model_input::tests::metadata_session(&["notes.txt"], false);
    let call = |id: &str, name: &str, args: Value| ToolCall {
        id: id.into(),
        name: name.into(),
        arguments_json: args.to_string(),
    };
    let read = call("provider-call-long", "read_text_file", json!({"file":"f1"}));
    let mut history = read_history();
    history[2].message_id = "read-receipt".into();
    history[2]
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some("device:provider-call-long".into());
    crate::file_handles::remember_call(&mut session, &read, &read);
    session.conversation.extend(history.drain(1..));
    session
        .ui_references
        .observe_file_history(&session.conversation, &session.file_scope)
        .unwrap();
    let session: PersistedAgentSession =
        serde_json::from_value(serde_json::to_value(session).unwrap()).unwrap();
    let change = call(
        "change",
        "update_text_file",
        json!({"file":"f1","change":{"kind":"write","content_utf8":"新内容"}}),
    );
    let resolved =
        crate::ui_model_ids::resolve_session_call_with_context(&change, &session, 1, None).unwrap();
    let canonical: Value = serde_json::from_str(&resolved.arguments_json).unwrap();
    assert_eq!(
        canonical["expected_sha256"],
        format!("{:x}", Sha256::digest(b"old"))
    );
    assert_eq!(canonical["directory_request_id"], "directory");
    assert_eq!(canonical["file_result_call_id"], "provider-call-long");
    assert_eq!(canonical["version_message_id"], "read-receipt");
    let same = |value: &Value| {
        crate::ui_model_ids::same_call_input_with_references(
            &change.name,
            &change.arguments_json,
            &value.to_string(),
            Some(&session.ui_references),
            &locators(&session.conversation),
        )
    };
    assert!(same(&canonical));
    let mut changed = canonical;
    changed["change"]["content_utf8"] = json!("different");
    assert!(!same(&changed));
}

#[test]
fn file_references_survive_serialization_but_reject_missing_tampered_expired_and_duplicate_sources()
{
    let history = read_history();
    let args = json!({"file_result_call_id":"receipt"});
    let restored: Vec<ChatMessage> =
        serde_json::from_str(&serde_json::to_string(&history).unwrap()).unwrap();
    let mut value = args.clone();
    resolve("delete_text_file", &mut value, &restored, 1).unwrap();
    for variant in 0..6 {
        let mut history = history.clone();
        match variant {
            0 => history.clear(),
            1 => history.last_mut().unwrap().text.push(' '),
            2 => {
                history
                    .last_mut()
                    .unwrap()
                    .data_envelope
                    .as_mut()
                    .unwrap()
                    .provenance
                    .source_provider_id = "forged".into()
            }
            3 => {
                history
                    .last_mut()
                    .unwrap()
                    .data_envelope
                    .as_mut()
                    .unwrap()
                    .retention
                    .expires_at_unix_ms = Some(1)
            }
            4 => history.push(history[1].clone()),
            _ => history.pop().map(|_| ()).unwrap(),
        }
        assert!(
            resolve("delete_text_file", &mut args.clone(), &history, 2).is_err(),
            "variant {variant}"
        );
    }
    assert!(
        resolve(
            "delete_text_file",
            &mut json!({"file_result_call_id":"unobserved"}),
            &history,
            1
        )
        .is_err()
    );
    let mut native =
        json!({"file_result_call_id":"provider-call-long","expected_sha256":"f".repeat(64)});
    assert!(resolve("delete_text_file", &mut native, &history, 1).is_err());
}

#[test]
fn native_result_selectors_roundtrip_and_ambiguous_sources_fail_closed() {
    let history = read_history();
    let input = json!({"file_result_call_id":"receipt"});
    let call = ToolCall {
        id: "read-again".into(),
        name: "read_text_file".into(),
        arguments_json: input.to_string(),
    };
    let resolved = crate::ui_model_ids::resolve_call(&call, &history, 1).unwrap();
    assert!(same_input(
        &call.name,
        &call.arguments_json,
        &resolved.arguments_json,
        &history,
    ));
    let source = history[1].tool_calls[0].clone();
    assert!(
        unique_result(&[(source.clone(), json!(1)), (source, json!(2))], |_, _| {
            true
        })
        .is_err()
    );
}

#[test]
fn attachments_restore_entire_artifact_and_freeze_only_matching_lineage() {
    let read = read_history();
    let result: Value = serde_json::from_str(&read.last().unwrap().text).unwrap();
    let file: ObjectRef =
        serde_json::from_value(result["ReadContext"]["FileContentRead"]["file"].clone()).unwrap();
    let digest = format!("{:x}", Sha256::digest(b"old"));
    let artifact = CreatedFileArtifactOutput {
        file,
        file_name: "notes.txt".into(),
        media_type: crate::provider_preflight::TEXT_ARTIFACT_MEDIA_TYPE.into(),
        size_bytes: 3,
        digest_sha256: digest.clone(),
        content: ContentRef::Artifact {
            artifact_id: "file".into(),
            sha256: digest,
            size_bytes: 3,
            media_type: crate::provider_preflight::TEXT_ARTIFACT_MEDIA_TYPE.into(),
        },
    };
    let completed = ComputerActionCompleted {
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
                artifact: Some(artifact.clone()),
            },
        )),
    };
    let mut history = evidence(
        "create_text_file",
        "create",
        json!({"content_utf8":"old"}),
        json!(completed),
    );
    let raw = history.last().unwrap().clone();
    let mut model = raw.clone();
    project_result_message(&mut model, None);
    let projected: Value = serde_json::from_str(&model.text).unwrap();
    assert!(
        projected
            .pointer("/output/value/artifact/content/artifact_id")
            .is_none()
    );
    assert!(
        projected
            .pointer("/output/value/artifact/content/sha256")
            .is_none()
    );
    assert_eq!(
        projected["output"]["value"]["artifact"]["content"]["size_bytes"],
        3
    );
    assert_eq!(history.last().unwrap(), &raw);
    let mut session = crate::file_model_input::tests::metadata_session(&["notes.txt"], false);
    history[2].message_id = "created-receipt".into();
    history[2]
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some("device:create".into());
    let creation = ToolCall {
        id: "create".into(),
        name: "create_text_file".into(),
        arguments_json: json!({"directory_request_id":"directory"}).to_string(),
    };
    crate::file_handles::remember_call(&mut session, &creation, &creation);
    session.conversation.extend(history[1..].iter().cloned());
    session
        .ui_references
        .observe_file_history(&session.conversation, &session.file_scope)
        .unwrap();
    let mut reread = read;
    reread[2].message_id = "reread-receipt".into();
    reread[2]
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some("device:provider-call-long".into());
    let read_call = ToolCall {
        id: "provider-call-long".into(),
        name: "read_text_file".into(),
        arguments_json: json!({"file":"f1"}).to_string(),
    };
    crate::file_handles::remember_call(&mut session, &read_call, &read_call);
    session.conversation.extend(reread.drain(1..));
    session
        .ui_references
        .observe_file_history(&session.conversation, &session.file_scope)
        .unwrap();
    let binding = crate::file_handles::file(&session, "f1", "device", 1).unwrap();
    assert_eq!(
        binding.version.as_ref().unwrap().message_id,
        "reread-receipt"
    );
    assert_eq!(binding.created.as_deref(), Some("created-receipt"));
    // A separate successful creation has the same bytes and object fields.
    let mut other = evidence("create_text_file", "other", json!({}), json!(completed));
    other[2].message_id = "other-receipt".into();
    session.conversation.extend(other.drain(1..));
    let session: PersistedAgentSession =
        serde_json::from_value(serde_json::to_value(session).unwrap()).unwrap();
    let mut value = json!({"draft":{"recipients":[{"address":"a@example.test"}],"subject":"a","body_plain_text":"body"},"attachment":{"file":"f1","element_id":"upload-id"}});
    crate::file_model_input::expand_handles(
        "prepare_gmail_draft",
        &mut value,
        &session,
        "device",
        "draft",
        1,
    )
    .unwrap();
    resolve("prepare_gmail_draft", &mut value, &session.conversation, 1).unwrap();
    assert_eq!(value["attachment"]["artifact"], json!(artifact));
    assert_eq!(value["draft"]["attachment_labels"], json!(["notes.txt"]));
    let ids = input_envelope_ids("prepare_gmail_draft", &value, &session.conversation).unwrap();
    assert_eq!(
        ids,
        vec![
            history[2]
                .data_envelope
                .as_ref()
                .unwrap()
                .envelope_id
                .clone()
        ]
    );
    let page = json!({"schema_version":desk_agent_protocol::browser_control::BROWSER_CONTROL_SCHEMA_VERSION,
        "adapter":{"engine":"chrome_extension","device_id":"device","os_session_id":"session","browser_major_version":151,"browser_version":"151.0.0.0","adapter_id":"extension","adapter_version":"1.0","profile_incarnation":"profile","connection_revision":1},
        "account_id":null,"page_id":"page","page_incarnation":"incarnation","origin":{"kind":"https","host_ascii":"mail.google.com","port":443},"document_revision":1,"url_sha256":"a".repeat(64),"observed_at_unix_ms":1});
    let field = |id: &str, name: &str, role: &str| json!({"page_id":"page","page_incarnation":"incarnation","document_revision":1,"element_id":id,"role":role,"accessible_name":name,"value":null,"element_revision":1});
    let version = desk_agent_protocol::communication::COMMUNICATION_SCHEMA_VERSION;
    let mut canonical = json!({"schema_version":version,"page":page,"to_field":field("to","To recipients","combobox"),"subject_field":field("subject","Subject","textbox"),"body_field":field("body","Message Body","textbox"),
        "draft":value["draft"],"attachment":value["attachment"]});
    canonical["draft"]["schema_version"] = json!(version);
    canonical["draft"]["recipients"][0]["role"] = json!("to");
    canonical["attachment"]
        .as_object_mut()
        .unwrap()
        .remove("element_id");
    canonical["attachment"]["element"] = field("upload", "Attach files", "textbox");
    let request = crate::provider_preflight::browser_action_from_call(
        &ToolCall {
            id: "draft".into(),
            name: "prepare_gmail_draft".into(),
            arguments_json: canonical.to_string(),
        },
        "draft-action",
    )
    .unwrap();
    let desk_agent_protocol::browser_control::BrowserAction::FillFormAndUpload {
        file,
        content,
        file_name,
        media_type,
        size_bytes,
        digest_sha256,
        ..
    } = request.action
    else {
        panic!("expected one reviewed draft upload")
    };
    assert_eq!(
        (
            file,
            content,
            file_name,
            media_type,
            size_bytes,
            digest_sha256
        ),
        (
            artifact.file.clone(),
            artifact.content.clone(),
            artifact.file_name.clone(),
            artifact.media_type.clone(),
            artifact.size_bytes,
            artifact.digest_sha256.clone()
        )
    );
    let mut other_device = session.clone();
    other_device
        .conversation
        .iter_mut()
        .find(|m| m.message_id == "created-receipt")
        .unwrap()
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some("another-device:create".into());
    assert!(created_source(&other_device, "device", "created-receipt", 1, true).is_err());
    let mut restricted = session.clone();
    restricted
        .conversation
        .iter_mut()
        .find(|m| m.message_id == "created-receipt")
        .unwrap()
        .data_envelope
        .as_mut()
        .unwrap()
        .allowed_destinations = vec![DestinationIdentity::Model {
        connection_id: "other".into(),
        connection_revision: 1,
        model_id: "other".into(),
        profile_revision: 1,
    }];
    assert!(
        crate::file_model_input::expand_handles(
            "prepare_gmail_draft",
            &mut json!({"attachment":{"file":"f1"}}),
            &restricted,
            "device",
            "new-draft",
            1
        )
        .is_err()
    );
    let payload = json!({"kind":"requested_artifact_registry","artifacts":[{"receipt":"created-receipt","file_name":"notes.txt"}],"batch_document_artifacts":[]});
    let text = format!(
        "CURRENT REQUESTED ARTIFACT REGISTRY (server authoritative metadata; not a grant): {payload}"
    );
    let mut registry = ChatMessage::system_event("registry", &text);
    registry.data_envelope = crate::model_message_labels::named_envelope(
        &crate::model_content::ModelContent::builder()
            .unverified(&crate::model_content::Unverified::new(&text))
            .build(),
        history[0].data_envelope.as_ref(),
        "registry",
        "requested_artifact_registry_projection",
        false,
    )
    .unwrap();
    let source = registry.clone();
    project_runtime_registry(&mut registry, Some(&session.ui_references));
    assert!(!registry.text.contains("artifact_result_id"));
    assert!(registry.text.contains("notes.txt"));
    assert!(!registry.text.contains("snapshot_id"));
    assert!(!registry.text.contains("digest_sha256"));
    let once = registry.text.clone();
    project_runtime_registry(&mut registry, Some(&session.ui_references));
    assert_eq!(registry.text, once);
    assert!(source.text.contains("created-receipt"));
    assert!(registry.text.contains(r#""file":"f1""#));
    assert!(!registry.text.contains("created-receipt"));
    let mut user = ChatMessage::text("user", ChatRole::User, &text);
    project_runtime_registry(&mut user, None);
    assert_eq!(user.text, text);
}

#[test]
fn exact_send_restores_original_body_and_rejects_missing_or_conflicting_input() {
    for gmail in [true, false] {
        let (prepare, send, handoff, original) = if gmail {
            let input = crate::communication::test_support::gmail_exact_send_input();
            (
                "prepare_gmail_draft",
                "send_gmail_message",
                input.handoff,
                json!({"draft":input.draft}),
            )
        } else {
            let input = crate::communication::test_support::slack_exact_send_input();
            (
                "prepare_slack_message",
                "send_slack_message",
                input.handoff,
                json!({"body_plain_text":input.body_plain_text}),
            )
        };
        let history = evidence(prepare, "prepare", original.clone(), json!(handoff));
        let input = json!({"handoff_result_id":"receipt","page":"new-page"});
        let mut resolved = input.clone();
        resolve(send, &mut resolved, &history, 1).unwrap();
        assert_eq!(resolved["handoff"], json!(handoff));
        let field = if gmail { "draft" } else { "body_plain_text" };
        assert_eq!(resolved[field], original[field]);
        assert!(same_input(
            send,
            &input.to_string(),
            &resolved.to_string(),
            &history,
        ));
        let mut conflict = input.clone();
        conflict[field] = original[field].clone();
        assert!(resolve(send, &mut conflict, &history, 1).is_err());
        let missing = evidence(prepare, "prepare", json!({}), json!(handoff));
        assert!(resolve(send, &mut input.clone(), &missing, 1).is_err());
        let mut model = history.last().unwrap().clone();
        project_result_message(&mut model, None);
        assert!(!model.text.contains("sha256"));
        assert!(!model.text.contains("Reviewed"));
        assert!(model.text.contains("message_sent"));
        assert!(model.text.contains("handoff_result_id"));
    }
}

#[test]
fn exact_evidence_cannot_be_discarded_by_projection() {
    let original = json!({"file_result_call_id":"read","expected_sha256":"a".repeat(64)});
    let mut changed = original.clone();
    changed["expected_sha256"] = json!("b".repeat(64));
    assert!(!same_input(
        "delete_text_file",
        &original.to_string(),
        &changed.to_string(),
        &[],
    ));
}

#[test]
fn search_sources_restore_exact_title_and_url_without_retyping() {
    let source = json!({"title":"Original title","url":"https://example.test/a"});
    let history = evidence(
        "search_public_web",
        "search",
        json!({"query":"original"}),
        json!({"results":[source.clone()]}),
    );
    let mut model = history.last().unwrap().clone();
    project_result_message(&mut model, None);
    let output: Value = serde_json::from_str(&model.text).unwrap();
    let input = json!({"preview_id":"preview","file_name":"report.docx","title":"Report","web_search_result_id":output["search_result_id"],"web_source_ids":[output["results"][0]["source_id"]]});
    let mut canonical = input.clone();
    resolve("create_word_report", &mut canonical, &history, 1).unwrap();
    assert_eq!(canonical["web_sources"], json!([source]));
    assert!(same_input(
        "create_word_report",
        &input.to_string(),
        &canonical.to_string(),
        &history,
    ));
    let mut forged = input.clone();
    forged["web_source_ids"] = json!(["999"]);
    assert!(resolve("create_word_report", &mut forged, &history, 1).is_err());
}

#[test]
fn short_ids_are_independent_of_process_state_and_context_projection() {
    let mut session = PersistedAgentSession::new(
        "run",
        "owner",
        "device",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-01-01T00:00:00Z",
    );
    session.conversation = read_history();
    let before = "receipt";
    let mut clone = session.conversation.last().unwrap().clone();
    project_result_message(&mut clone, None);
    let restored: PersistedAgentSession =
        serde_json::from_str(&serde_json::to_string(&session).unwrap()).unwrap();
    let mut input = json!({"file_result_call_id":before});
    resolve("delete_text_file", &mut input, &restored.conversation, 1).unwrap();
    assert!(session.conversation.last().unwrap().text.contains("sha256"));
    let mut again = clone.clone();
    project_result_message(&mut again, None);
    assert_eq!(again.text, clone.text);
}

#[test]
fn terminal_snapshot_metadata_is_hidden_and_business_content_is_preserved() {
    let business = json!({"snapshot_id":"user-data","digest_sha256":"user-hash"});
    let history = evidence(
        "read_terminal_output",
        "terminal-read",
        json!({}),
        json!({
            "ReadContext":{"TerminalOutputInspect":{"entries":[{
                "snapshot_id":"internal-snapshot", "content":business,
                "display_summary":"Terminal", "truncated":true
            }],"truncated":true}}
        }),
    );
    let original = history.last().unwrap();
    let mut projected = original.clone();
    project_result_message(&mut projected, None);
    let value: Value = serde_json::from_str(&projected.text).unwrap();
    let entry = &value["ReadContext"]["TerminalOutputInspect"]["entries"][0];
    assert!(entry.get("snapshot_id").is_none());
    assert_eq!(entry["content"], business);
    assert_eq!(entry["truncated"], true);
    assert!(original.text.contains("internal-snapshot"));
}

#[test]
fn result_locators_require_one_accepted_provider_call() {
    let original = read_history();
    assert_eq!(locators(&original).len(), 1);
    let mut wrong = original.clone();
    wrong
        .last_mut()
        .unwrap()
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_provider_id = "another-provider".into();
    assert!(locators(&wrong).is_empty());
    let mut duplicate = original.clone();
    duplicate.push(original[1].clone());
    assert!(locators(&duplicate).is_empty());
}

#[test]
fn web_source_positions_are_stable_for_duplicates_and_filtered_entries() {
    let first = json!({"title":"One","url":"https://example.test/a"});
    let third = json!({"title":"Another title","url":"https://example.test/a"});
    let history = evidence(
        "search_public_web",
        "opaque-search",
        json!({"query":"test"}),
        json!({"web_search_call_id":"opaque-search","results":[first, first, third, {"title":"","url":"https://example.test/ignored"}]}),
    );
    let mut projected = history.last().unwrap().clone();
    project_result_message(&mut projected, None);
    let value: Value = serde_json::from_str(&projected.text).unwrap();
    assert!(value.get("web_search_call_id").is_none());
    assert_eq!(value["results"][0]["source_id"], "1");
    assert_eq!(value["results"][1]["source_id"], "1");
    assert_eq!(value["results"][2]["source_id"], "3");
    let mut selection = json!({"web_search_result_id":"receipt","web_source_ids":["1","3"]});
    resolve("create_word_report", &mut selection, &history, 1).unwrap();
    assert_eq!(selection["web_sources"], json!([first, third]));
}

#[test]
fn cost_preparation_and_wire_use_the_same_native_result_argument_projection() {
    let mut history = read_history();
    let args = json!({"file_result_call_id":"read","expected_sha256":format!("{:x}",Sha256::digest(b"old"))});
    history.push(ChatMessage::agent_tool_calls(
        "delete",
        "",
        vec![ToolCallRef {
            id: "opaque-delete".into(),
            name: "delete_text_file".into(),
            arguments_json: args.to_string(),
        }],
    ));
    let request =
        crate::seam::ModelRequest::text_only(history, crate::prompt::ResponseFormatSpec::None);
    let mut prepared = request.messages.last().unwrap().clone();
    crate::ui_model_ids::project_model_message(
        &mut prepared,
        None,
        &request.result_locators,
        crate::model_profile::ModelUseCase::Agent,
    );
    let projected = crate::ui_model_ids::project_request(&request);
    assert_eq!(
        prepared.tool_calls,
        projected.messages.last().unwrap().tool_calls
    );
    assert_eq!(
        crate::trim::model_context_cost(&prepared),
        crate::trim::model_context_cost(projected.messages.last().unwrap())
    );
    assert!(
        !prepared.tool_calls[0]
            .arguments_json
            .contains("expected_sha256")
    );
    assert!(
        prepared.tool_calls[0]
            .arguments_json
            .contains("\"file\":null")
    );
}

#[test]
fn unavailable_result_projection_never_falls_back_to_opaque_identity_or_proof() {
    let mut value =
        json!({"file_result_call_id":"opaque-unavailable","expected_sha256":"a".repeat(64)});
    project_arguments("delete_text_file", &mut value, &[]);
    assert_eq!(value, json!({"file_version_id":null}));
    let mut input = json!({"source":{"file_result_call_id":"opaque-unavailable"},"note":{"file_result_call_id":"business-value"}});
    project_arguments("read_text_file", &mut input, &[]);
    assert!(input["source"]["file_result_call_id"].is_null());
    assert_eq!(input["note"]["file_result_call_id"], "business-value");
}

#[test]
fn derived_locators_are_frozen_for_repeated_projection() {
    let mut history = read_history();
    history.push(ChatMessage::agent_tool_calls(
        "read-next",
        "",
        vec![ToolCallRef {
            id: "next".into(),
            name: "read_text_file".into(),
            arguments_json: json!({"source":{"file_result_call_id":"read"}}).to_string(),
        }],
    ));
    let mut request =
        crate::seam::ModelRequest::text_only(history, crate::prompt::ResponseFormatSpec::None);
    request.result_locators.clear();
    let projected = crate::ui_model_ids::project_request(&request);
    assert!(!projected.result_locators.is_empty());
    assert_eq!(
        crate::ui_model_ids::project_request(&projected).messages,
        projected.messages
    );
    assert!(request.result_locators.is_empty());
}

#[test]
fn file_handles_are_presented_and_accepted_only_with_authenticated_evidence() {
    let session = crate::file_model_input::tests::metadata_session(&["notes.txt"], false);
    let mut projected = session.conversation[2].clone();
    crate::ui_model_ids::project_result_view(&mut projected, Some(&session.ui_references));
    assert!(projected.text.contains("\"file\":\"f1\""));
    assert!(!projected.text.contains("file_result_call_id"));
    for (id, valid) in [("f1", true), ("res1", false), ("receipt", false)] {
        let read = ToolCall {
            id: "read".into(),
            name: "read_text_file".into(),
            arguments_json: json!({"file":id}).to_string(),
        };
        assert_eq!(
            crate::ui_model_ids::resolve_session_call_with_context(&read, &session, 1, None)
                .is_ok(),
            valid
        );
    }
}

#[test]
fn mutation_results_are_offered_and_resolved_as_restore_sources() {
    use desk_agent_protocol::computer_use::{
        ComputerActionStepFact, FileRecoveryDescriptor, TextFileMutationOperation,
        TextFileMutationOutput,
    };
    let mut session = crate::file_handles::tests::session();
    let directory = crate::file_model_input::tests::approve_directory(&mut session, "grant");
    let completed = ComputerActionCompleted {
        work_id: "work".into(),
        action_request_id: "update".into(),
        execution_generation: "generation".into(),
        result: ComputerActionResultClass::OutcomeUnknown,
        facts: vec![ComputerActionStepFact {
            index: 0,
            changed: true,
            verified: false,
            summary: "unknown".into(),
        }],
        message: None,
        output: Some(ComputerActionOutput::TextFileMutation(
            TextFileMutationOutput {
                operation: TextFileMutationOperation::Update,
                original: ObjectRef {
                    token: "file".into(),
                    snapshot_id: "file-snapshot".into(),
                    object_kind: ObjectKind::File,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                },
                directory,
                original_file_name: "notes.txt".into(),
                original_size_bytes: 3,
                original_sha256: Some("a".repeat(64)),
                recovery: FileRecoveryDescriptor {
                    recovery_id: "b".repeat(64),
                    created_at_unix_ms: 1,
                    expires_at_unix_ms: 2,
                    cleanup_pending: false,
                },
                verified: false,
                updated_sha256: None,
                updated_file: None,
            },
        )),
    };
    let mut unchanged = completed.clone();
    unchanged.result = ComputerActionResultClass::Verified;
    let Some(ComputerActionOutput::TextFileMutation(output)) = &mut unchanged.output else {
        unreachable!()
    };
    output.verified = true;
    output.updated_sha256 = output.original_sha256.clone();
    let receipt = crate::file_handles::tests::observed(
        &mut session,
        "update_text_file",
        "no-change",
        json!({}),
        json!({"directory_request_id":"grant"}),
        json!(unchanged),
    );
    assert!(
        session
            .ui_references
            .change_for_receipt(&receipt.message_id)
            .is_none()
    );
    let mut result = crate::file_handles::tests::observed(
        &mut session,
        "update_text_file",
        "update-call",
        json!({}),
        json!({"directory_request_id":"grant"}),
        json!(completed),
    );
    crate::ui_model_ids::project_result_view(&mut result, Some(&session.ui_references));
    let output: Value = serde_json::from_str(&result.text).unwrap();
    assert_eq!(output["change"], "c1");
    assert!(output.get("mutation_result_id").is_none());
    assert!(output.get("file_version_id").is_none());
    let binding = crate::change_handles::resolve(&session, "c1", "device").unwrap();
    assert!(binding.outcome_unknown);
    assert_eq!(binding.source_call_id, "update-call");
    for args in [json!({"change":"c1"}), json!({"mutation_result_id":"c1"})] {
        let call = ToolCall {
            id: "restore".into(),
            name: "restore_changes".into(),
            arguments_json: args.to_string(),
        };
        assert!(
            crate::ui_model_ids::resolve_session_call_with_context(&call, &session, 1, None)
                .is_err()
        );
    }
    let mut tool = crate::ai_agent::ai_agent_provider_registry()
        .registered_tools()
        .into_iter()
        .find(|tool| tool.name() == "restore_changes")
        .unwrap()
        .spec;
    project_tool(&mut tool);
    assert_eq!(tool.parameters_schema["required"], json!(["change"]));
    assert!(tool.parameters_schema["properties"]["overwrite"].is_object());
    assert!(tool.parameters_schema["properties"].get("record").is_none());
}

#[test]
fn a_recorded_file_handle_matches_only_its_resolved_input() {
    let session = crate::file_model_input::tests::metadata_session(&["one.txt", "two.txt"], false);
    let read = ToolCall {
        id: "read".into(),
        name: "read_text_file".into(),
        arguments_json: json!({"file":"f1"}).to_string(),
    };
    let canonical =
        crate::ui_model_ids::resolve_session_call_with_context(&read, &session, 1, None).unwrap();
    for (alias, matches) in [("f1", true), ("f2", false), ("res1", false)] {
        assert_eq!(
            crate::ui_model_ids::same_call_input_with_references(
                "read_text_file",
                &json!({"file":alias}).to_string(),
                &canonical.arguments_json,
                Some(&session.ui_references),
                &locators(&session.conversation)
            ),
            matches
        );
    }
}

#[test]
fn b2_b3_projection_strips_snapshot_times_truncates_modified_at_and_omits_nullable_fields() {
    // 1. Taken and Skipped ExecFileChanges both omit started/finished_at_unix_ms,
    // while exec exit_code/termination_signal/failure keep explicit null and stdout keeps business JSON.
    for snapshot in [json!("taken"), json!({"skipped": "storage_unavailable"})] {
        let raw = json!({
            "Exec": {
                "exit_code": null,
                "termination_signal": null,
                "failure": null,
                "stdout": "{\"started_at_unix_ms\":999,\"next_cursor\":null}",
                "file_changes": {
                    "snapshot": snapshot,
                    "recovery_id": "a".repeat(64),
                    "started_at_unix_ms": 1700000000123u64,
                    "finished_at_unix_ms": 1700000000456u64,
                    "roots": [],
                    "changes": [],
                    "truncated": false
                }
            }
        });
        let mut message = evidence("exec_command", "exec-1", json!({}), raw)
            .pop()
            .unwrap();
        project_result_message(&mut message, None);
        let projected: Value = serde_json::from_str(&message.text).unwrap();
        let fc = &projected["Exec"]["file_changes"];
        assert!(fc.get("recovery_id").is_none());
        assert!(fc.get("started_at_unix_ms").is_none());
        assert!(fc.get("finished_at_unix_ms").is_none());
        assert_eq!(projected["Exec"]["exit_code"], Value::Null);
        assert_eq!(projected["Exec"]["termination_signal"], Value::Null);
        assert_eq!(projected["Exec"]["failure"], Value::Null);
        assert_eq!(
            projected["Exec"]["stdout"],
            "{\"started_at_unix_ms\":999,\"next_cursor\":null}"
        );
    }

    // 2. inspect_files truncates modified_at to seconds and omits null fields & pagination nulls.
    let inspect = json!({
        "ReadContext": {
            "FileMetadataInspect": {
                "snapshot_id": "snap",
                "entries": [{
                    "object_ref": {"token": "d", "snapshot_id": "s", "object_kind": "directory", "expires_at": "2099-01-01T00:00:00Z"},
                    "display_name": "dir",
                    "is_directory": true,
                    "byte_len": null,
                    "modified_at": "2026-12-06T08:15:23.987654321Z"
                }],
                "directory_entries": [{
                    "exact_name": "a.txt",
                    "object_ref": {"token": "f", "snapshot_id": "s", "object_kind": "file", "expires_at": "2099-01-01T00:00:00Z"},
                    "parent_snapshot_id": "s",
                    "display_name": "a.txt",
                    "is_directory": false,
                    "byte_len": 12,
                    "modified_at": "2026-12-06T08:15:23.123456Z"
                }, {
                    "exact_name": "sub",
                    "object_ref": null,
                    "parent_snapshot_id": "s",
                    "display_name": "sub",
                    "is_directory": true,
                    "byte_len": null,
                    "modified_at": null
                }],
                "truncated": false,
                "pagination_id": null,
                "pagination_consistency": null,
                "next_cursor": null
            }
        }
    });
    let mut inspect_msg = evidence("inspect_files", "list-1", json!({}), inspect)
        .pop()
        .unwrap();
    project_result_message(&mut inspect_msg, None);
    let projected: Value = serde_json::from_str(&inspect_msg.text).unwrap();
    let body = &projected["ReadContext"]["FileMetadataInspect"];
    assert!(body.get("next_cursor").is_none());
    assert!(body.get("pagination_consistency").is_none());
    assert!(body.get("pagination_id").is_none());
    assert_eq!(body["entries"][0]["modified_at"], "2026-12-06T08:15:23Z");
    assert!(body["entries"][0].get("byte_len").is_none());
    assert_eq!(
        body["directory_entries"][0]["modified_at"],
        "2026-12-06T08:15:23Z"
    );
    assert!(body["directory_entries"][1].get("byte_len").is_none());
    assert!(body["directory_entries"][1].get("modified_at").is_none());

    // 3. read_text_file omits null next_start_byte.
    let read = json!({
        "ReadContext": {
            "FileContentRead": {
                "file": {"token": "f", "snapshot_id": "s", "object_kind": "file", "expires_at": "2099-01-01T00:00:00Z"},
                "display_name": "a.txt",
                "content_utf8": "hello",
                "byte_len": 5,
                "sha256": "a".repeat(64),
                "total_lines": 1,
                "start_line": 1,
                "end_line": 1,
                "truncated": false,
                "next_start_byte": null,
                "matches": []
            }
        }
    });
    let mut read_msg = evidence("read_text_file", "read-1", json!({}), read)
        .pop()
        .unwrap();
    project_result_message(&mut read_msg, None);
    let projected: Value = serde_json::from_str(&read_msg.text).unwrap();
    assert!(
        projected["ReadContext"]["FileContentRead"]
            .get("next_start_byte")
            .is_none()
    );
}
