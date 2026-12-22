use super::*;
use crate::{chat::ToolCallRef, prompt::ResponseFormatSpec, seam::ModelRequest};
use desk_agent_protocol::data_lineage::DestinationIdentity;

pub(crate) fn history(tool: &str, value: Value) -> Vec<ChatMessage> {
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
    let mut result = ChatMessage::tool_result("result", "call", value.to_string());
    result.tool_ok = Some(true);
    result.data_envelope = crate::model_message_labels::named_envelope(
        &crate::model_content::ModelContent::builder()
            .unverified(&crate::model_content::Unverified::new(&result.text))
            .build(),
        owner.data_envelope.as_ref(),
        "call",
        tool,
        false,
    )
    .unwrap();
    if let Some(capability) =
        crate::ai_agent::ai_agent_provider_registry().capability_for_tool(tool)
    {
        result
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_provider_id = crate::ai_agent::ai_agent_provider_registry()
            .provider_for_capability(&capability.wire.capability_id)
            .unwrap()
            .wire
            .provider_id
            .clone();
    }
    vec![
        owner,
        ChatMessage::agent_tool_calls(
            "producer",
            "",
            vec![ToolCallRef {
                id: "call".into(),
                name: tool.into(),
                arguments_json: "{}".into(),
            }],
        ),
        result,
    ]
}

fn project(tool: &str, value: Value) -> Value {
    let request = ModelRequest::text_only(history(tool, value), ResponseFormatSpec::None);
    let original = serde_json::to_string(&request.messages).unwrap();
    let projected = project_request(&request);
    eprintln!(
        "{tool}: {} -> {} model text bytes",
        request.messages.last().unwrap().text.len(),
        projected.messages.last().unwrap().text.len()
    );
    assert_eq!(serde_json::to_string(&request.messages).unwrap(), original);
    assert_eq!(
        project_request(&projected).messages.last().unwrap().text,
        projected.messages.last().unwrap().text
    );
    serde_json::from_str(&projected.messages.last().unwrap().text).unwrap()
}

#[test]
fn public_web_keeps_sources_and_trust_but_hides_network_evidence() {
    let result = project(
        "search_public_web",
        json!({"schema_version":1,"configuration_revision":9,"web_search_call_id":"long-call","query_sha256":"query-hash","response_sha256":"response-hash","response_bytes":200,"untrusted_external_content":true,"connector":{"connector_id":"test","display_name":"Search","requires_api_key":true,"experimental":false},"searched_at":42,"results":[{"title":"Business sha256","url":"https://example.test/a","snippet":"schema_version=9"}]}),
    );
    for field in [
        "schema_version",
        "configuration_revision",
        "web_search_call_id",
        "query_sha256",
        "response_sha256",
        "response_bytes",
        "result_summary",
    ] {
        assert!(result.get(field).is_none(), "{field}");
    }
    assert_eq!(result["results"][0]["source_id"], "1");
    assert_eq!(result["results"][0]["snippet"], "schema_version=9");
    assert_eq!(result["untrusted_external_content"], true);
    assert!(result["connector"].get("requires_api_key").is_none());
    let result = project(
        "fetch_public_web_page",
        json!({"sha256":"hash","body_bytes":100,"untrusted_external_content":true,"requested_url":"https://example.test/a","final_url":"https://example.test/b","excerpt":"sha256: user data","fetched_at":42}),
    );
    assert!(result.get("sha256").is_none());
    assert_eq!(result["excerpt"], "sha256: user data");
    assert_eq!(result["final_url"], "https://example.test/b");
}

#[test]
fn source_and_memory_versions_have_distinct_model_purposes() {
    use desk_agent_protocol::ai_agent::source::{
        AgentSourceLocator, AgentSourceResolution, SourceAvailability,
    };
    let locator = AgentSourceLocator {
        conversation_id: "a".repeat(64),
        root_conversation_id: "a".repeat(64),
        message_id: Some("long-message".into()),
        input_event_id: None,
        action_id: None,
        result_id: None,
        fragment_index: 0,
        byte_start: 0,
        byte_end: 42,
    };
    let source = AgentSourceResolution {
        source_id: "src_compact".into(),
        revision: 9,
        availability: SourceAvailability::Partial,
        locator: Some(locator),
        source_device: None,
        content: Some("Original body revision=9".into()),
        recorded_at_unix_ms: Some(42),
        statement_timezone: Some("Asia/Shanghai".into()),
        notice: Some("Partial source".into()),
    };
    let messages = history("read_memory_source", json!(source));
    let mut refs = crate::ui_references::UiReferenceState::default();
    refs.observe(&messages).unwrap();
    let mut request = ModelRequest::text_only(messages.clone(), ResponseFormatSpec::None);
    request.ui_references = Some(refs.clone());
    let projected = project_request(&request);
    let view: Value = serde_json::from_str(&projected.messages.last().unwrap().text).unwrap();
    assert_eq!(view["conversation_id"], "cv1");
    assert!(view.get("root_conversation_id").is_none());
    assert!(view.get("locator").is_none());
    assert!(view.get("revision").is_none());
    assert_eq!(view["availability"], "partial");
    assert_eq!(view["content"], source.content.unwrap());
    let original_request = json!({"queries":["test"], "conversation_ids":["cv1"]});
    let search: desk_agent_protocol::ai_agent::history::ConversationSearchRequest =
        serde_json::from_value(original_request.clone()).unwrap();
    let restored: crate::ui_references::UiReferenceState =
        serde_json::from_str(&serde_json::to_string(&refs).unwrap()).unwrap();
    assert_eq!(
        restored
            .resolve_conversation_request(&search)
            .unwrap()
            .conversation_ids,
        vec!["a".repeat(64)]
    );
    assert_eq!(search.conversation_ids, vec!["cv1"]);
    let mut forged = search.clone();
    forged.conversation_ids = vec!["cv99".into()];
    assert!(restored.resolve_conversation_request(&forged).is_err());
    assert!(
        crate::ui_references::UiReferenceState::default()
            .resolve_conversation_request(&search)
            .is_err()
    );
    let view = project(
        "manage_memories",
        json!({"outcome":"applied","memory":{"memory_id":"mem_compact","revision":7,"content":"sha256 is useful","context":null},"control_receipt":{"operation_id":"native-op","outcome":"applied","reason":"memory_forget","affected_count":1,"control_generation":8,"memory_state_generation":9,"cleanup_pending":true}}),
    );
    assert_eq!(view["memory"]["revision"], 7);
    assert!(view["memory"].get("context").is_none());
    assert_eq!(view["control_receipt"]["affected_count"], 1);
    for field in [
        "operation_id",
        "control_generation",
        "memory_state_generation",
        "cleanup_pending",
    ] {
        assert!(view["control_receipt"].get(field).is_none());
    }
}

#[test]
fn live_document_protocol_data_gets_aliases_without_touching_business_data() {
    use desk_agent_protocol::computer_use::{
        ComputerUseAdapterKind, ComputerUseAdapterRef, LiveDocumentInspectOutput,
        LiveDocumentProjection, ObjectKind, ObjectRef,
    };
    let reference = ObjectRef {
        token: "long-document-token".into(),
        snapshot_id: "snapshot".into(),
        object_kind: ObjectKind::Document,
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    let inspect = LiveDocumentInspectOutput {
        snapshot_id: "snapshot".into(),
        adapter: ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::MacosAccessibility,
            version: "1".into(),
        },
        projection: LiveDocumentProjection::Document {
            document: reference,
            body_text: "{\"sha256\":\"body\",\"revision\":0,\"enabled\":false}".into(),
            body_sha256: "a".repeat(64),
        },
        batch_source: None,
    };
    let value = json!(desk_agent_protocol::OperationOutput::ReadContext(
        desk_agent_protocol::ReadContextOutput::DocumentLiveInspect(inspect)
    ));
    let messages = history("inspect_live_document", value);
    let mut refs = crate::ui_references::UiReferenceState::default();
    refs.observe(&messages).unwrap();
    let mut request = ModelRequest::text_only(messages, ResponseFormatSpec::None);
    request.ui_references = Some(refs);
    let projected = project_request(&request);
    let view: Value = serde_json::from_str(&projected.messages.last().unwrap().text).unwrap();
    let body = &view["ReadContext"]["DocumentLiveInspect"];
    assert_eq!(body["projection"]["data"]["document"]["id"], "doc1");
    assert!(body.get("adapter").is_none());
    assert!(body["projection"]["data"].get("body_sha256").is_none());
    assert_eq!(
        body["projection"]["data"]["body_text"],
        "{\"sha256\":\"body\",\"revision\":0,\"enabled\":false}"
    );
}

#[test]
fn capacity_status_and_preview_do_not_imply_business_completion() {
    let view = project(
        "exec_command",
        json!({"status":"attachment_capacity","result_stored":false,"original_result_sha256":"hash","notice":"Do not repeat the action"}),
    );
    assert!(view.get("original_result_sha256").is_none());
    assert_eq!(view["result_stored"], false);
    assert_eq!(view["status"], "attachment_capacity");
    let view = project(
        "preview_computer_action",
        json!({"schema_version":1,"adapter":{"kind":"macos_accessibility","version":1},"risk":"high","reversible":false,"data_egress":true,"actions":[{"before_summary":"Before","after_intent":"After"}]}),
    );
    assert!(view.get("adapter").is_none());
    assert!(view.get("schema_version").is_none());
    assert_eq!(view["risk"], "high");
    assert_eq!(view["reversible"], false);
    let view = project(
        "load_conversation_history",
        json!({"unavailable_count":0,"availability_notice":"Repeated notice","messages":[],"has_more":false}),
    );
    assert!(view.get("availability_notice").is_none());
    let view = project(
        "load_conversation_history",
        json!({"unavailable_count":1,"availability_notice":"Missing authorization","messages":[],"has_more":false}),
    );
    assert_eq!(view["availability_notice"], "Missing authorization");
}

#[test]
fn native_completion_keeps_business_hash_and_false_verification() {
    use desk_agent_protocol::computer_use::*;
    let artifact = CreatedFileArtifactOutput {
        file: ObjectRef {
            token: "file-token".into(),
            snapshot_id: "snapshot".into(),
            object_kind: ObjectKind::File,
            expires_at: "2099-01-01T00:00:00Z".into(),
        },
        file_name: "report.xlsx".into(),
        media_type: office_batch::XLSX_MEDIA_TYPE.into(),
        size_bytes: 42,
        digest_sha256: "a".repeat(64),
        content: desk_agent_protocol::data_lineage::ContentRef::Artifact {
            artifact_id: ObjectRef {
                token: "file-token".into(),
                snapshot_id: "snapshot".into(),
                object_kind: ObjectKind::File,
                expires_at: "2099-01-01T00:00:00Z".into(),
            }
            .token,
            sha256: "a".repeat(64),
            size_bytes: 42,
            media_type: office_batch::XLSX_MEDIA_TYPE.into(),
        },
    };
    let completed = ComputerActionCompleted {
        work_id: "native-work".into(),
        action_request_id: "native-request".into(),
        execution_generation: "native-generation".into(),
        result: ComputerActionResultClass::ChangedButUnverified,
        facts: vec![ComputerActionStepFact {
            index: 0,
            changed: true,
            verified: false,
            summary: "Saved but not verified".into(),
        }],
        message: None,
        output: Some(ComputerActionOutput::FileArtifact(artifact.clone())),
    };
    for tool in [
        "patch_spreadsheet_copy",
        "replace_document_copy_body",
        "patch_presentation_copy",
    ] {
        let view = project(tool, json!(completed));
        for key in ["work_id", "action_request_id", "execution_generation"] {
            assert!(view.get(key).is_none());
        }
        assert_eq!(view["result"], "changed_but_unverified");
        assert_eq!(view["facts"][0]["verified"], false);
        assert_eq!(
            view["output"]["value"]["digest_sha256"],
            artifact.digest_sha256
        );
        assert!(view["output"]["value"].get("validation_sha256").is_none());
        assert!(view["output"]["value"].get("validation_byte_len").is_none());
    }
}

#[test]
fn typed_live_sheet_references_roundtrip() {
    use desk_agent_protocol::{OperationOutput, ReadContextOutput, computer_use::*};
    let reference = |token: &str, object_kind: ObjectKind| ObjectRef {
        token: token.into(),
        snapshot_id: "observation".into(),
        object_kind,
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    let doc = reference("native-document", ObjectKind::Document);
    let worksheet = reference("native-sheet", ObjectKind::Worksheet);
    let range = reference("native-range", ObjectKind::Range);
    let adapter = ComputerUseAdapterRef {
        kind: ComputerUseAdapterKind::IworkNumbers,
        version: crate::ai_agent::IWORK_ADAPTER_VERSION.into(),
    };
    let sheet = LiveDocumentInspectOutput {
        snapshot_id: "observation".into(),
        adapter,
        projection: LiveDocumentProjection::Spreadsheet {
            document: doc,
            worksheet,
            range,
            sheet_name: "Sheet 1".into(),
            table_name: "Table 1".into(),
            address: "A1".into(),
            value: "0".into(),
            formula: None,
            formatted_value: "0".into(),
        },
        batch_source: None,
    };
    let tool = "inspect_live_spreadsheet";
    let output = ReadContextOutput::SpreadsheetLiveInspect(sheet);
    let path = "/ReadContext/SpreadsheetLiveInspect/projection/data";
    let original = json!(OperationOutput::ReadContext(output));
    let messages = history(tool, original.clone());
    let mut refs = crate::ui_references::UiReferenceState::default();
    refs.observe(&messages).unwrap();
    let mut request = ModelRequest::text_only(messages.clone(), ResponseFormatSpec::None);
    request.ui_references = Some(refs.clone());
    let projected = project_request(&request);
    let view: Value = serde_json::from_str(&projected.messages.last().unwrap().text).unwrap();
    let data = view.pointer(path).unwrap();
    assert_eq!(data["document"]["id"], "doc1");
    assert_eq!(data["range"]["id"], "r1");
    assert_eq!(data["worksheet"]["id"], "ws1");
    let call = crate::chat::ToolCall {
        id: "next".into(),
        name: tool.into(),
        arguments_json: json!({"target_id":"r1","max_bytes":1024}).to_string(),
    };
    let (expanded, expected) = refs.expand_call(&call).unwrap();
    let resolved = resolve_call_with_references(&expanded, &messages, 1, &expected).unwrap();
    crate::ui_references::UiReferenceState::validate_resolved(&expected, &resolved).unwrap();
    let native: Value = serde_json::from_str(&resolved.arguments_json).unwrap();
    assert_eq!(native["target"]["token"], "native-range");
}

#[test]
fn failed_call_status_and_background_business_results_keep_their_meaning() {
    let mut messages = history(
        "exec_command",
        json!({"result":"outcome_unknown","diagnostic":{"code":"EIO","message":"No conclusive receipt"},"stdout":"user sha256 field","exit_code":null}),
    );
    messages.last_mut().unwrap().tool_ok = Some(false);
    let request = ModelRequest::text_only(messages.clone(), ResponseFormatSpec::None);
    let view = project_request(&request);
    let value: Value = serde_json::from_str(&view.messages.last().unwrap().text).unwrap();
    assert_eq!(value["tool_call_status"], "returned_error");
    assert_eq!(value["result"], "outcome_unknown");
    assert_eq!(value["diagnostic"]["code"], "EIO");
    messages.last_mut().unwrap().role = ChatRole::UntrustedOutput;
    let background = project_request(&ModelRequest::text_only(messages, ResponseFormatSpec::None));
    let value: Value = serde_json::from_str(&background.messages.last().unwrap().text).unwrap();
    assert_eq!(value["result"], "outcome_unknown");
    assert_eq!(value["stdout"], "user sha256 field");
}

#[test]
fn browser_completion_header_is_hidden_after_nested_browser_projection() {
    use desk_agent_protocol::{
        browser_control::{BROWSER_CONTROL_SCHEMA_VERSION, BrowserActionResult},
        computer_use::*,
    };
    let page = json!({"schema_version":BROWSER_CONTROL_SCHEMA_VERSION,"adapter":{"engine":"chrome_extension","device_id":"device","os_session_id":"session","browser_major_version":144,"browser_version":"144.0.0.0","adapter_id":"extension","adapter_version":"1.0","profile_incarnation":"profile","connection_revision":1},"page_id":"native-page","page_incarnation":"incarnation","origin":{"kind":"https","host_ascii":"example.com","port":443},"document_revision":1,"url_sha256":"a".repeat(64),"observed_at_unix_ms":1});
    let browser:BrowserActionResult=serde_json::from_value(json!({"schema_version":BROWSER_CONTROL_SCHEMA_VERSION,"call_id":"call","outcome":"snapshot_captured","page":page,"snapshot":{"schema_version":BROWSER_CONTROL_SCHEMA_VERSION,"page":page,"elements":[],"truncated":false,"captured_at_unix_ms":1},"form_readback":[],"completed_at_unix_ms":2})).unwrap();
    browser.validate().unwrap();
    let completed = ComputerActionCompleted {
        work_id: "private-work".into(),
        action_request_id: "private-request".into(),
        execution_generation: "private-generation".into(),
        result: ComputerActionResultClass::Verified,
        facts: vec![],
        message: None,
        output: Some(ComputerActionOutput::Browser(browser)),
    };
    for role in [ChatRole::Tool, ChatRole::UntrustedOutput] {
        let mut messages = history("browser_take_snapshot", json!(completed));
        messages.last_mut().unwrap().role = role;
        let request = ModelRequest::text_only(messages, ResponseFormatSpec::None);
        let view = project_request(&request);
        let value: Value = serde_json::from_str(&view.messages.last().unwrap().text).unwrap();
        for key in ["work_id", "action_request_id", "execution_generation"] {
            assert!(value.get(key).is_none());
        }
        assert_eq!(value["output"]["value"]["outcome"], "snapshot_captured");
        assert!(value["output"]["value"]["page"].get("adapter").is_none());
        assert_eq!(value["result"], "verified");
    }
}

#[test]
fn typed_history_inventory_and_memory_search_keep_uncertainty_coverage_and_fact_versions() {
    use desk_agent_protocol::ai_agent::{history::*, memory::*, source::*};
    let device = AgentSourceDevice {
        device_ref: "dev_compact".into(),
        recorded_name: None,
        current_name: Some("Laptop".into()),
        historical: true,
    };
    let coverage = AgentHistoryCoverage {
        retained_from_unix_ms: Some(1),
        retained_until_unix_ms: Some(100),
        indexed_through_unix_ms: Some(50),
        pending: 1,
        failed: 2,
        has_gaps: true,
        partial: true,
        reasons: vec!["index incomplete".into()],
    };
    let native = NativeStatusProjection {
        native_id: "t_compact".into(),
        kind: "mail".into(),
        state: "unknown".into(),
        revision: Some(7),
        observed_at_unix_ms: 42,
        historical: true,
        source_id: "src_native".into(),
        source_device: Some(device.clone()),
    };
    let summary = NativeStatusSummary {
        source_id: "src_inventory".into(),
        source_revision: 3,
        additional_sources: vec![AgentSourceRef {
            kind: AgentSourceKind::NativeStatus,
            id: "src_extra".into(),
            revision: Some(4),
            role: SourceRefRole::Evidence,
        }],
        last_recorded_at_unix_ms: 42,
        items: vec![native.clone()],
        additional_count: 0,
        pending_count: 1,
        unknown_count: 1,
        no_native_task: false,
        has_more: true,
    };
    let search = ConversationSearchResult {
        hits: vec![ConversationSearchHit {
            source_id: "src_hit".into(),
            revision: 3,
            kind: AgentSourceKind::NativeStatus,
            locator: AgentSourceLocator {
                conversation_id: "conversation".into(),
                root_conversation_id: "root".into(),
                message_id: None,
                input_event_id: None,
                action_id: None,
                result_id: None,
                fragment_index: 0,
                byte_start: 0,
                byte_end: 3,
            },
            source_device: Some(device.clone()),
            conversation_title: Some("Report".into()),
            snippet: "Recorded outcome is unknown".into(),
            recorded_at_unix_ms: 42,
            statement_timezone: "America/Los_Angeles".into(),
            native_action_at_unix_ms: None,
            native_action_interval: None,
            native_time_basis: None,
            native_status_summary: Some(summary),
        }],
        scope: AgentDeviceScope::AllMyDevices,
        effective_queries: vec![vec!["report".into()]],
        retrieval_mode: "bm25_rrf".into(),
        has_more: true,
        next_cursor: Some("native-cursor".into()),
        scope_changed: true,
        coverage: coverage.clone(),
    };
    let view = project("search_conversations", json!(search));
    let summary = &view["hits"][0]["native_status_summary"];
    assert!(summary.get("source_revision").is_none());
    assert!(summary["items"][0].get("revision").is_none());
    assert!(summary["additional_sources"][0].get("revision").is_none());
    assert_eq!(summary["items"][0]["historical"], true);
    assert_eq!(summary["items"][0]["state"], "unknown");
    assert_eq!(summary["no_native_task"], false);
    assert_eq!(summary["unknown_count"], 1);
    assert_eq!(view["scope_changed"], true);
    assert_eq!(view["coverage"], json!(coverage));
    assert_eq!(view["next_cursor"], "native-cursor");
    let read = ConversationReadResult {
        conversation_id: "conversation".into(),
        messages: vec![],
        related_results: vec![native],
        previous_cursor: None,
        next_cursor: None,
        source_observed_through_unix_ms: 42,
        actual_bytes: 100,
        has_more: false,
        partial: true,
        reasons: vec!["missing source".into()],
    };
    let view = project("read_conversation", json!(read));
    assert!(view["related_results"][0].get("revision").is_none());
    assert_eq!(view["related_results"][0]["state"], "unknown");
    assert_eq!(view["partial"], true);

    let memories = MemorySearchResult {
        memories: vec![MemoryRecord {
            memory_id: "mem_compact".into(),
            revision: 8,
            scope: MemoryScope::Personal,
            source_device: Some(device),

            summary: "Prefer Chinese".into(),
            content: "Use Chinese".into(),
            context: Some("Owner preference".into()),
            status: MemoryStatus::PendingConflict,
            source_ids: vec!["src_hit".into()],
            observed_at_unix_ms: 1,
            updated_at_unix_ms: 42,
            last_accessed_at_unix_ms: 42,
            valid_from_unix_ms: 1,
            valid_until_unix_ms: None,
        }],
        effective_queries: vec![vec!["language".into()]],
        has_more: false,
        next_cursor: None,
        memory_state_generation: 99,
        coverage: coverage.clone(),
    };
    let view = project("search_memories", json!(memories));
    assert!(view.get("memory_state_generation").is_none());
    assert_eq!(view["memories"][0]["revision"], 8);
    assert_eq!(view["memories"][0]["status"], "pending_conflict");
    assert_eq!(view["memories"][0]["context"], "Owner preference");
    assert_eq!(view["coverage"], json!(coverage));
}

#[test]
fn attachment_pages_share_inline_projection_and_keep_original_proof_on_small_stacks() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        std::thread::Builder::new().stack_size(bytes).spawn(|| {
            use crate::conversation_attachment::{batch::*, model_read, read::ReadPage};
            let raw=json!({"conversation_id":"a".repeat(64),"messages":[{"source_id":"src_compact","message_id":"long-message","revision":3,"role":"assistant","content":"零".repeat(6000),"recorded_at_unix_ms":42,"statement_timezone":"Asia/Shanghai","source_device":{"device_ref":"dev_compact","recorded_name":null,"current_name":"Laptop","historical":true}}],"related_results":[],"previous_cursor":null,"next_cursor":null,"source_observed_through_unix_ms":42,"actual_bytes":6000,"has_more":false,"partial":false,"reasons":[]});
            let history=history("read_conversation",raw.clone());
            let result=history.last().unwrap();
            let mut delivery=prepare_delivery_with_forced(&DeliveryIdentity {conversation_id:"run",actor_id:"owner",device_id:"device",message_id:"result",tool_call_id:"call"},vec![OutputPart {name:"result".into(),content:PartContent::Json(result.text.clone()),source_truncated:false}],&[true],1).unwrap();
            let mut part=delivery.attachments.remove(0);part.metadata.source_envelope=result.data_envelope.clone();
            let original=part.clone();
            let mut refs=crate::ui_references::UiReferenceState::default();refs.observe_attachment(&part).unwrap();
            let mut input=model_read::Input {attachment_id:part.metadata.attachment_id.clone(),cursor:None,query:None,start_line:None,end_line:None,regex:true,case_sensitive:true,context_lines:0,max_bytes:Some(512)};
            let mut body=String::new();let mut pages=0;
            loop {
                let (wire,proof)=model_read::text_page_with_references(&part,&input,"read",100000,None,&crate::model_observability::tool::ToolObservation::default(),&crate::redaction::CustomRules::none(),&Default::default(),&mut refs).unwrap();
                assert_eq!(proof.projection_version,2);
                let page:ReadPage=serde_json::from_str(&wire).unwrap();
                body.push_str(&page.content.unwrap().text);
                pages+=1;
                let Some(cursor)=page.cursor else { break; };
                let call=crate::chat::ToolCall {id:"next".into(),name:"read_conversation_attachment".into(),arguments_json:json!({"attachment_id":input.attachment_id,"cursor":cursor}).to_string()};
                let (expanded,_)=refs.expand_call(&call).unwrap();
                input.cursor=serde_json::from_str::<Value>(&expanded.arguments_json).unwrap()["cursor"].as_str().map(str::to_owned);
            }
            assert!(pages>1);
            let view:Value=serde_json::from_str(&body).unwrap();
            assert_eq!(view["conversation_id"],"cv1");
            assert!(view["messages"][0].get("message_id").is_none());
            assert!(view["messages"][0].get("revision").is_none());
            assert_eq!(view["messages"][0]["content"],raw["messages"][0]["content"]);
            assert_eq!(part.content,original.content);part.metadata.verify(&part.content).unwrap();
            let mut inline=result.clone();project_result_view(&mut inline,Some(&refs), None);
            assert_eq!(serde_json::from_str::<Value>(&inline.text).unwrap(),view);
        }).unwrap().join().unwrap();
    }
}

#[test]
fn memory_history_model_view_keeps_native_ids_versions_and_recording_times() {
    let memory = crate::native_ids::stable(crate::native_ids::Kind::Memory, &"history-memory");
    let source = crate::native_ids::fixture_source_id(&"old-source");
    let raw = json!({"memory_id":memory,"current_revision":2,"versions":[{
        "revision":1,"content":"Call me sss","context":null,"status":"superseded",
        "recorded_at_unix_ms":1234,"source_ids":[source]}],"has_more":false,"next_cursor":null,"partial":false,"reasons":[]});
    let request = crate::seam::ModelRequest::text_only(
        history("read_memory_history", raw),
        crate::prompt::ResponseFormatSpec::None,
    );
    let view = project_request(&request);
    let result: Value = serde_json::from_str(&view.messages.last().unwrap().text).unwrap();
    assert_eq!(result["memory_id"], memory);
    assert_eq!(result["versions"][0]["source_ids"][0], source);
    assert_eq!(result["versions"][0]["revision"], 1);
    assert_eq!(result["versions"][0]["recorded_at_unix_ms"], 1234);
    assert!(result["versions"][0].get("context").is_none());
}

#[test]
fn model_tool_copies_omit_canonicalization_keywords_but_keep_byte_limits() {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let mut request = ModelRequest::text_only(vec![], ResponseFormatSpec::None);
    request.tools = registry
        .registered_tools()
        .into_iter()
        .map(|tool| tool.spec)
        .collect();
    assert!(request.tools.iter().any(|tool| {
        tool.parameters_schema
            .to_string()
            .contains("x-canonical-omit-default")
    }));
    let projected = project_request(&request);
    let wire = serde_json::to_string(&projected.tools).unwrap();
    assert!(!wire.contains("x-canonical-omit-default"));
    assert!(wire.contains("\"default\":\"cpu_desc\""));
    assert!(wire.contains("x-maxUtf8Bytes"));
}

#[test]
fn the_gateway_sees_original_arguments_and_paired_notices_on_the_wire_only() {
    let mut agent = ChatMessage::agent_tool_calls(
        "assistant",
        String::new(),
        vec![
            crate::chat::ToolCallRef {
                id: "json".into(),
                name: "inspect_desktop_ui".into(),
                arguments_json: "{}".into(),
            },
            crate::chat::ToolCallRef {
                id: "text".into(),
                name: "read_terminal_output".into(),
                arguments_json: "{}".into(),
            },
        ],
    );
    agent.normalized_inputs.insert(
        "json".into(),
        crate::model_input::lenient::NormalizedInput {
            original: r#"{"verbose":true}"#.into(),
            notice: "Ignored unsupported input fields: verbose.".into(),
        },
    );
    agent.normalized_inputs.insert(
        "text".into(),
        crate::model_input::lenient::NormalizedInput {
            original: r#"{"limit":null}"#.into(),
            notice: "Null optional fields were treated as omitted: limit.".into(),
        },
    );
    let json_result = ChatMessage::tool_result("r1", "json", r#"{"nodes":[]}"#);
    let text_result = ChatMessage::tool_result("r2", "text", "plain output");
    let untouched = ChatMessage::tool_result("r3", "other", r#"{"ok":true}"#);
    let request = ModelRequest::text_only(
        vec![
            agent,
            json_result.clone(),
            text_result.clone(),
            untouched.clone(),
        ],
        ResponseFormatSpec::None,
    );
    let projected = project_request(&request);
    assert_eq!(
        projected.messages[0].tool_calls[0].arguments_json,
        r#"{"verbose":true}"#
    );
    assert_eq!(
        projected.messages[0].tool_calls[1].arguments_json,
        r#"{"limit":null}"#
    );
    assert_eq!(request.messages[0].tool_calls[0].arguments_json, "{}");
    let json: Value = serde_json::from_str(&projected.messages[1].text).unwrap();
    assert_eq!(
        json["input_notice"],
        "Ignored unsupported input fields: verbose."
    );
    assert_eq!(json["nodes"], json!([]));
    assert_eq!(
        projected.messages[2].text,
        "plain output\nNull optional fields were treated as omitted: limit."
    );
    assert!(!projected.messages[3].text.contains("input_notice"));
    assert_eq!(request.messages[1].text, json_result.text);
    assert_eq!(request.messages[2].text, text_result.text);
}

#[test]
fn desktop_ui_inspect_final_result_view_keeps_hints_negative_facts_and_short_ids() {
    use desk_agent_protocol::{
        OperationOutput, ReadContextOutput,
        computer_use::{
            ApplicationState, ComputerUseAdapterKind, ComputerUseAdapterRef, ObjectKind, ObjectRef,
            UiInspectOutput, UiNodeProjection,
        },
    };

    let empty_truncated =
        OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(UiInspectOutput {
            retirements: vec![],
            application_token: None,
            wait: None,
            snapshot_id: "empty-snap".into(),
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::MacosAccessibility,
                version: "1".into(),
            },
            nodes: vec![],
            application_state: None,
            focus_node: None,
            context_ancestors: Vec::new(),
            context_edges: Vec::new(),
            owner_selectable_windows: vec![],
            truncated: true,
        }));
    let empty_serialized = crate::ui_model_output::serialize(&empty_truncated).unwrap();
    let mut empty_msgs = history(
        "inspect_desktop_ui",
        serde_json::from_str(&empty_serialized).unwrap(),
    );
    let mut empty_refs = crate::ui_references::UiReferenceState::default();
    empty_refs.observe(&empty_msgs).unwrap();
    let mut empty_view_msg = empty_msgs.pop().unwrap();
    project_result_view(&mut empty_view_msg, Some(&empty_refs), None);
    let empty_view: Value = serde_json::from_str(&empty_view_msg.text).unwrap();
    let empty_body = &empty_view["ReadContext"]["DesktopUiInspect"];
    let search_hint = empty_body["search_hint"].as_str().unwrap();
    let truncation_hint = empty_body["truncation_hint"].as_str().unwrap();
    assert!(search_hint.contains("running application names only"));
    assert!(search_hint.contains("truncated=false"));
    assert!(search_hint.contains("does not prove absence"));
    assert!(truncation_hint.contains("do not infer absence or unsupported capability"));
    assert!(!search_hint.contains("wait"));
    assert!(!truncation_hint.contains("wait"));
    // Strictly smaller than legacy static hint lengths (793 + 662 bytes).
    assert!(empty_view_msg.text.len() < empty_serialized.len() + 64);
    assert!(search_hint.len() + truncation_hint.len() < 750);

    let catalog =
        OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(UiInspectOutput {
            retirements: vec![],
            application_token: None,
            wait: None,
            snapshot_id: "cat-snap".into(),
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::MacosAccessibility,
                version: "1".into(),
            },
            nodes: vec![UiNodeProjection {
                location: Default::default(),
                application_state: Some(ApplicationState::Foreground),
                element_id: None,
                collapsed_children: 0,
                ancestor_path: vec![],
                native_id: None,
                object_ref: ObjectRef {
                    token: "opaque-application-token-secret".into(),
                    snapshot_id: "identity".into(),
                    object_kind: ObjectKind::Application,
                    expires_at: String::new(),
                },
                parent_index: None,
                role: "application".into(),
                name: Some("Notes".into()),
                value: None,
                is_protected: false,
                focused: None,
                selected: None,
                text_selection: None,
                editable: None,
                toggle_state: None,
                enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
                supported_actions: vec![],
            }],
            application_state: None,
            focus_node: None,
            context_ancestors: Vec::new(),
            context_edges: Vec::new(),
            owner_selectable_windows: vec![],
            truncated: false,
        }));
    let cat_serialized = crate::ui_model_output::serialize(&catalog).unwrap();
    let mut cat_msgs = history(
        "inspect_desktop_ui",
        serde_json::from_str(&cat_serialized).unwrap(),
    );
    let mut cat_refs = crate::ui_references::UiReferenceState::default();
    cat_refs.observe(&cat_msgs).unwrap();
    let mut cat_view_msg = cat_msgs.pop().unwrap();
    project_result_view(&mut cat_view_msg, Some(&cat_refs), None);
    let cat_view: Value = serde_json::from_str(&cat_view_msg.text).unwrap();
    let cat_body = &cat_view["ReadContext"]["DesktopUiInspect"];
    let window_hint = cat_body["window_discovery_hint"].as_str().unwrap();
    assert!(window_hint.contains("windows have not been queried"));
    assert!(window_hint.contains("not the application ID"));
    assert!(!window_hint.contains("wait"));
    assert!(window_hint.len() < 280);
    assert!(
        !cat_view_msg
            .text
            .contains("opaque-application-token-secret")
    );
    let app_id = cat_body["nodes"][0]["object_ref"]["id"].as_str().unwrap();
    assert!(
        app_id.starts_with('a'),
        "expected short app id, got {app_id}"
    );
}

#[test]
fn project_tool_is_idempotent_and_guides_set_value_for_background_input() {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let tools = registry.registered_tools();
    for name in [
        crate::tool_names::INSPECT_DESKTOP_UI,
        "execute_ui_actions",
        "send_background_input",
    ] {
        let mut spec = tools
            .iter()
            .find(|t| t.spec.name == name)
            .unwrap()
            .spec
            .clone();
        project_tool(&mut spec);
        let once = serde_json::to_value(&spec).unwrap();
        project_tool(&mut spec);
        let twice = serde_json::to_value(&spec).unwrap();
        assert_eq!(twice, once, "project_tool must be idempotent for {name}");
        if name == "send_background_input" {
            assert!(spec.description.contains("execute_ui_actions set_value"));
            assert!(spec.description.contains("NUL rejected"));
        }
    }
}

#[test]
fn inspect_desktop_ui_projection_does_not_induce_wait_and_preserves_negative_facts() {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let base_spec = registry
        .registered_tools()
        .into_iter()
        .find(|t| t.spec.name == crate::tool_names::INSPECT_DESKTOP_UI)
        .unwrap()
        .spec;
    let mut with_wait = base_spec.clone();
    assert!(
        with_wait.parameters_schema["properties"]
            .get("wait")
            .is_some()
    );
    project_tool(&mut with_wait);

    let mut without_wait = base_spec;
    without_wait.parameters_schema["properties"]
        .as_object_mut()
        .unwrap()
        .remove("wait");
    project_tool(&mut without_wait);
    assert!(
        without_wait.parameters_schema["properties"]
            .get("wait")
            .is_none()
    );
    assert_eq!(without_wait.description, with_wait.description);
    assert!(!without_wait.description.contains("wait="));
    for fact in [
        "first search running apps",
        "increasing UI depth cannot find a non-running app",
        "missing window entries do not mean capture is unavailable",
        "No + means no actions",
        "Omitted names, values and parents give no additional information",
        "enabled=? have no actions",
        "Recheck unknown state only when needed",
        "Use only listed actions by full name",
        "Invoke dispatch does not confirm its effect",
        "loc=hidden/outside_visible_area/unavailable omits bounds and does not rule out semantic actions",
        "case_sensitive=true",
        "regex=false for literal substrings",
    ] {
        assert!(without_wait.description.contains(fact), "missing {fact}");
    }
}

#[test]
fn sent_model_output_freezes_first_send_skips_attachments_and_respects_mutators() {
    use crate::chat::SentModelOutput;
    use crate::conversation_attachment::model_read::{Input as AttachmentReadInput, ReadReceipt};
    use crate::model_content::{Labelling, ModelContent, Unverified};

    let raw = r#"{"schema_version":1,"configuration_revision":9,"web_search_call_id":"long-call","query_sha256":"query-hash","response_sha256":"response-hash","response_bytes":200,"untrusted_external_content":true,"connector":{"connector_id":"test","display_name":"Search","requires_api_key":true,"experimental":false},"searched_at":42,"results":[{"title":"Business","url":"https://example.test/a","snippet":"ok"}]}"#;
    let msgs = history("search_public_web", serde_json::from_str(raw).unwrap());
    let result_id = msgs.last().unwrap().message_id.clone();

    let mut attach_msg = ChatMessage::tool_result("attach-result", "call-attach", "ephemeral body");
    attach_msg.attachment_read = Some(Box::new(ReadReceipt {
        input: AttachmentReadInput {
            attachment_id: "att-1".into(),
            cursor: None,
            query: None,
            start_line: Some(1),
            end_line: Some(2),
            regex: true,
            case_sensitive: true,
            context_lines: 0,
            max_bytes: None,
        },
        projection_version: 1,
        body_bytes: 14,
        original_envelope: None,
        consumed: false,
        released: false,
    }));

    let mut identical_msg = ChatMessage::tool_result("identical-result", "call-id", "plain text");

    let mut conversation = msgs;
    conversation.push(attach_msg);
    conversation.push(identical_msg.clone());

    let sent_ids: std::collections::HashSet<String> = conversation
        .iter()
        .map(|message| message.message_id.clone())
        .collect();
    let request = ModelRequest::text_only(conversation.clone(), ResponseFormatSpec::None);

    let extracted = extract_first_sent_tool_outputs(&request, &sent_ids, &conversation);
    assert_eq!(extracted.len(), 2);
    assert!(
        !extracted.iter().any(|(id, _)| id == "attach-result"),
        "ephemeral attachment_read bodies must not freeze sent_model_output"
    );
    let projected = extracted
        .iter()
        .find(|(id, _)| id == &result_id)
        .unwrap()
        .1
        .clone();
    assert!(
        matches!(projected, SentModelOutput::Projected(ref text) if !text.contains("response_sha256"))
    );
    let identical = extracted
        .iter()
        .find(|(id, _)| id == "identical-result")
        .unwrap()
        .1
        .clone();
    assert_eq!(identical, SentModelOutput::Identical);

    // Already-frozen messages are not extracted a second time.
    conversation[2].sent_model_output = Some(projected.clone());
    let second = extract_first_sent_tool_outputs(&request, &sent_ids, &conversation);
    assert!(!second.iter().any(|(id, _)| id == &result_id));

    // Model egress strips sent_model_output so wire payloads stay unchanged.
    assert!(
        project_request(&ModelRequest::text_only(
            conversation.clone(),
            ResponseFormatSpec::None
        ))
        .messages
        .iter()
        .all(|m| m.sent_model_output.is_none())
    );

    // image_input strip preserves Projected and promotes Identical -> Projected(pre-placeholder).
    let mut projected_msg = conversation[2].clone();
    projected_msg.replace_content_for_image_strip("stripped".into(), None);
    assert_eq!(projected_msg.sent_model_output, Some(projected.clone()));

    identical_msg.sent_model_output = Some(SentModelOutput::Identical);
    identical_msg.replace_content_for_image_strip(
        format!(
            "plain text\n{}",
            crate::image_input::IMAGE_NOT_RETAINED_PLACEHOLDER
        ),
        None,
    );
    assert_eq!(
        identical_msg.sent_model_output,
        Some(SentModelOutput::Projected("plain text".into()))
    );

    // Business content mutators clear sent_model_output.
    let mut cleared = projected_msg.clone();
    cleared.replace_content("replaced".into(), None);
    assert!(cleared.sent_model_output.is_none());

    let content = ModelContent::builder()
        .unverified(&Unverified::new("new body"))
        .build();
    let cleared = projected_msg
        .clone()
        .with_content(
            &content,
            Labelling {
                issuing: None,
                call_id: "call",
                source: crate::model_message_labels::ServerResultSource::DirectoryPauseToolCall,
                request_only: true,
            },
        )
        .unwrap();
    assert!(cleared.sent_model_output.is_none());

    let cleared = projected_msg.with_host_label(&content, None);
    assert!(cleared.sent_model_output.is_none());
}
