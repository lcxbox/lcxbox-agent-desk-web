use super::*;
use crate::{agent_policy::PERSONAL_AGENT_POLICY_REVISION, ai_agent::ai_agent_provider_registry};
use serde_json::json;

const NOW: u64 = 1_800_000_000_000;

#[test]
fn directory_selector_is_in_exact_input_but_never_becomes_a_native_path() {
    let with_selector = call(
        "create_text_file",
        json!({"directory_request_id":"approved-directory", "file_name":"notes.txt", "content_utf8":"hello"}),
    );
    let action = artifact_action_from_call(&with_selector).unwrap();
    let encoded = serde_json::to_string(&action).unwrap();
    assert!(!encoded.contains("approved-directory"));
    let preflight = ArtifactCallPreflight::build(
        &ai_agent_provider_registry(),
        ProductSurface::OssPersonalOwner,
        &with_selector,
        &[directory()],
        NOW,
    )
    .unwrap();
    assert!(
        preflight
            .canonical_input_json()
            .contains("approved-directory")
    );
    let bad = call(
        "create_text_file",
        json!({"directory_request_id":{"token":"forged"}, "file_name":"notes.txt", "content_utf8":"hello"}),
    );
    assert!(artifact_action_from_call(&bad).is_err());
}

#[test]
fn text_creation_accepts_empty_files_but_enforces_the_utf8_byte_budget() {
    for content in [String::new(), "文".repeat(21_845)] {
        assert!(
            artifact_action_from_call(&call(
                "create_text_file",
                json!({"file_name":"notes.txt", "content_utf8":content})
            ))
            .is_ok()
        );
    }
    assert!(
        artifact_action_from_call(&call(
            "create_text_file",
            json!({"file_name":"notes.txt", "content_utf8":"文".repeat(21_846)})
        ))
        .is_err()
    );
}

fn directory() -> ObjectRef {
    ObjectRef {
        token: "opaque-directory".into(),
        snapshot_id: "directory-snapshot".into(),
        object_kind: ObjectKind::Directory,
        expires_at: desk_utils::datetime::rfc3339(
            jiff::Timestamp::from_millisecond((NOW + 60_000) as i64).unwrap(),
        ),
    }
}

fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: format!("call-{name}"),
        name: name.into(),
        arguments_json: arguments.to_string(),
    }
}

#[test]
fn both_orchestrators_derive_closed_create_new_artifacts() {
    let cases = [
        (
            call(
                "create_text_file",
                json!({"file_name":"notes.txt","content_utf8":"hello"}),
            ),
            Capability::FileArtifactCreateConfirmed,
        ),
        (
            call(
                "create_workbook",
                json!({"preview_id":"preview-1","file_name":"merged.xlsx"}),
            ),
            Capability::SpreadsheetWorkbookCreateConfirmed,
        ),
        (
            call(
                "create_formula_workbook",
                json!({
                    "preview_id":"preview-1",
                    "file_name":"formula.xlsx",
                    "target_cell":"Merged!C2",
                    "formula":"=SUM(Merged!A2:B2)",
                    "locale":"en-US-a1"
                }),
            ),
            Capability::SpreadsheetFormulaWorkbookCreateConfirmed,
        ),
        (
            call(
                "create_word_report",
                json!({
                    "preview_id":"preview-1",
                    "file_name":"report.docx",
                    "title":"Report",
                    "web_search_call_id":"search-1",
                    "web_sources":[{"title":"Source","url":"https://example.com/source"}]
                }),
            ),
            Capability::WordDocumentCreateConfirmed,
        ),
        (
            call(
                "create_local_message_draft",
                json!({
                    "file_name":"message.draft.txt",
                    "draft":{
                        "schema_version":desk_agent_protocol::communication::COMMUNICATION_SCHEMA_VERSION,
                        "recipients":[{"role":"to","address":"person@example.com","display_name":null}],
                        "subject":"Subject",
                        "body_plain_text":"Body",
                        "attachment_labels":[]
                    }
                }),
            ),
            Capability::CommunicationLocalDraftCreateConfirmed,
        ),
    ];
    let registry = ai_agent_provider_registry();
    for (call, expected_capability) in cases {
        for surface in [
            ProductSurface::OssPersonalOwner,
            ProductSurface::ManagerPersonalOwner,
        ] {
            let preflight =
                ArtifactCallPreflight::build(&registry, surface, &call, &[directory()], NOW)
                    .unwrap();
            assert_eq!(preflight.target(), &directory());
            assert_eq!(preflight.required_capability(), expected_capability);
            let authority = preflight
                .grant_call(&ProviderCallSubject {
                    actor_id: "owner",
                    run_id: "run",
                    input_revision: 1,
                    target_device_id: "device",
                    policy_revision: PERSONAL_AGENT_POLICY_REVISION,
                    readiness_revision: 9,
                    now_unix_ms: NOW,
                })
                .unwrap();
            assert_eq!(authority.surface, surface);
            assert_eq!(authority.resource_scope, preflight.resource_scope());
            assert_eq!(authority.operation_scope, ["create_new_artifact"]);
            assert!(authority.export_destinations.is_empty());
            assert_eq!(authority.item_count, 1);
        }
    }
}

#[test]
fn artifact_preflight_rejects_ambiguous_directory_and_unbounded_inputs() {
    let registry = ai_agent_provider_registry();
    let valid = call(
        "create_text_file",
        json!({"file_name":"notes.txt","content_utf8":"hello"}),
    );
    assert!(
        ArtifactCallPreflight::build(
            &registry,
            ProductSurface::ManagerPersonalOwner,
            &valid,
            &[],
            NOW,
        )
        .is_err()
    );
    assert!(
        ArtifactCallPreflight::build(
            &registry,
            ProductSurface::ManagerPersonalOwner,
            &valid,
            &[directory(), directory()],
            NOW,
        )
        .is_err()
    );
    for invalid in [
        call(
            "create_text_file",
            json!({"file_name":"notes.txt","content_utf8":null}),
        ),
        call(
            "create_text_file",
            json!({"file_name":"../notes.txt","content_utf8":"hello"}),
        ),
        call(
            "create_workbook",
            json!({"preview_id":"preview-1","file_name":"merged.txt"}),
        ),
        call(
            "create_word_report",
            json!({
                "preview_id":"preview-1",
                "file_name":"report.docx",
                "title":"Report",
                "web_sources":[{"title":"invented","url":"https://example.com"}]
            }),
        ),
    ] {
        assert!(
            ArtifactCallPreflight::build(
                &registry,
                ProductSurface::ManagerPersonalOwner,
                &invalid,
                &[directory()],
                NOW,
            )
            .is_err()
        );
    }
}

#[test]
fn formula_policy_digest_is_computed_by_the_shared_validator() {
    let call = call(
        "create_formula_workbook",
        json!({
            "preview_id":"preview-1",
            "file_name":"formula.xlsx",
            "target_cell":"Merged!C2",
            "formula":"=SUM(Merged!A2:B2)",
            "locale":"en-US-a1"
        }),
    );
    let FilePatchAction::CreateSpreadsheetFormulaArtifact {
        formula_policy_digest_sha256,
        ..
    } = artifact_action_from_call(&call).unwrap()
    else {
        panic!("expected formula artifact")
    };
    assert_eq!(formula_policy_digest_sha256.len(), 64);
}

#[test]
fn document_conversion_binds_both_resources_and_the_earliest_expiry_on_both_hosts() {
    let registry = ai_agent_provider_registry();
    let mut source = directory();
    source.object_kind = ObjectKind::File;
    source.token = "source-file".into();
    source.expires_at = desk_utils::datetime::rfc3339(
        jiff::Timestamp::from_millisecond((NOW + 30_000) as i64).unwrap(),
    );
    let action = call(
        "convert_document",
        json!({"source":{"kind":"artifact_result", "file_result_call_id":"observed-source"}, "output_name":"converted.pdf", "conversion":{"kind":"markdown_to_pdf"}}),
    );
    let mut explicit_pages: serde_json::Value =
        serde_json::from_str(&action.arguments_json).unwrap();
    explicit_pages["conversion"]["pages"] = json!([]);
    let explicit = call(&action.name, explicit_pages.clone());
    explicit_pages["conversion"]["pages"] = json!([{"start":1,"end":2}]);
    assert_ne!(
        canonical_tool_permission_input_json(&action.name, explicit_pages).unwrap(),
        canonical_tool_permission_input_json(
            &action.name,
            serde_json::from_str(&action.arguments_json).unwrap(),
        )
        .unwrap(),
    );
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let plan = ArtifactCallPreflight::build_document(
            &registry,
            surface,
            &action,
            &source,
            Some("c".repeat(64)),
            &directory(),
            NOW,
        )
        .unwrap();
        let explicit_plan = ArtifactCallPreflight::build_document(
            &registry,
            surface,
            &explicit,
            &source,
            Some("c".repeat(64)),
            &directory(),
            NOW,
        )
        .unwrap();
        assert_eq!(
            plan.canonical_input_json(),
            explicit_plan.canonical_input_json()
        );
        assert_eq!(plan.resource_scope().len(), 2);
        assert_eq!(plan.valid_until_unix_ms(), NOW + 30_000);
        assert_eq!(
            plan.resource_scope(),
            fresh_object_resource_scope(&[source.clone(), directory()])
        );
        assert!(
            ArtifactCallPreflight::build_document(
                &registry, surface, &action, &source, None, &source, NOW
            )
            .is_err()
        );
        assert!(
            ArtifactCallPreflight::build_document(
                &registry,
                surface,
                &action,
                &source,
                None,
                &directory(),
                NOW + 30_001
            )
            .is_err()
        );

        let mut concrete = source.clone();
        concrete.expires_at.clear();
        let mut parent = directory();
        parent.expires_at.clear();
        let after_wait = |source: &ObjectRef, parent: &ObjectRef| {
            ArtifactCallPreflight::build_document(
                &registry,
                surface,
                &action,
                source,
                None,
                parent,
                NOW + 86_400_001,
            )
        };
        let plan = after_wait(&concrete, &parent).unwrap();
        assert_eq!(plan.resource_scope().len(), 2);
        assert_eq!(plan.valid_until_unix_ms(), u64::MAX);
        parent.expires_at = "bad".into();
        assert!(after_wait(&concrete, &parent).is_err());
        parent.expires_at.clear();
        concrete.expires_at = "bad".into();
        assert!(after_wait(&concrete, &parent).is_err());
    }
}
