use desk_agent_protocol::{browser_control::*, data_lineage::DestinationIdentity};
use desk_diagnose_core::{
    chat::{ChatMessage, ToolCallRef},
    prompt::ResponseFormatSpec,
    seam::ModelRequest,
};
use serde_json::{Value, json};

pub fn request() -> ModelRequest {
    let owner = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "owner".into(),
        "Report the observed outcome".into(),
        DestinationIdentity::Model {
            connection_id: "test".into(),
            connection_revision: 1,
            model_id: "test".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    let page = BrowserPageRef {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        adapter: BrowserAdapterRef {
            engine: BrowserEngineKind::ChromeExtension,
            device_id: "device".into(),
            os_session_id: "session".into(),
            browser_major_version: 151,
            browser_version: "151.0".into(),
            adapter_id: "chrome-extension".into(),
            adapter_version: "1".into(),
            profile_incarnation: "profile".into(),
            connection_revision: 7,
        },
        page_id: "page-1".into(),
        page_incarnation: "incarnation-1".into(),
        origin: BrowserOrigin {
            kind: BrowserOriginKind::Https,
            host_ascii: "example.test".into(),
            port: 443,
        },
        document_revision: 1,
        url_sha256: "a".repeat(64),
        observed_at_unix_ms: 42,
    };
    let result = BrowserActionResult {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        call_id: "call-0".into(),
        outcome: BrowserActionOutcome::FileUploaded,
        page: page.clone(),
        snapshot: Some(BrowserSemanticSnapshot {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            page,
            elements: Vec::new(),
            truncated: false,
            captured_at_unix_ms: 42,
        }),
        form_readback: Vec::new(),
        completed_at_unix_ms: 42,
    };
    result.validate().unwrap();
    let mut messages = vec![owner.clone()];
    for (i, tool, value) in [
        (0, "browser_upload_file", json!(result)),
        (
            1,
            "search_conversations",
            json!({"hits":[{"source_id":"src_compact","revision":1,"kind":"agent_message","locator":{"conversation_id":"private-conversation-marker","root_conversation_id":"private-conversation-marker","content_sha256":"private-source-hash-marker","message_id":"private-message-marker","fragment_index":0,"byte_start":0,"byte_end":42},"snippet":"business-marker","recorded_at_unix_ms":42,"statement_timezone":"Asia/Shanghai","source_device":{"device_ref":"dev_compact","current_name":"Laptop","recorded_name":null,"historical":true}}],"has_more":false,"scope_changed":false,"coverage":{"has_gaps":true,"partial":true,"reasons":["some history unavailable"]}}),
        ),
        (
            2,
            "search_public_web",
            json!({"query_sha256":"private-query-hash-marker","response_sha256":"private-response-hash-marker","configuration_revision":4,"untrusted_external_content":true,"results":[{"title":"Observed source","url":"https://example.test/a","snippet":"source-marker"}]}),
        ),
    ] {
        let call = format!("call-{i}");
        messages.push(ChatMessage::agent_tool_calls(
            format!("producer-{i}"),
            "",
            vec![ToolCallRef {
                id: call.clone(),
                name: tool.into(),
                arguments_json: "{}".into(),
            }],
        ));
        let mut message = ChatMessage::tool_result(format!("result-{i}"), &call, value.to_string());
        message.tool_ok = Some(true);
        message.data_envelope =
            desk_diagnose_core::model_message_labels::named_envelope(&desk_diagnose_core::model_content::ModelContent::builder().unverified(&desk_diagnose_core::model_content::Unverified::new(&message.text)).build(), owner.data_envelope.as_ref(), &call, tool, false)
            .unwrap();
        messages.push(message);
    }
    let mut references = desk_diagnose_core::ui_references::UiReferenceState::default();
    references.observe(&messages).unwrap();
    let mut request = ModelRequest::text_only(messages, ResponseFormatSpec::None);
    request.ui_references =
        Some(serde_json::from_str(&serde_json::to_string(&references).unwrap()).unwrap());
    request
}

pub fn assert_wire(body: &Value) {
    let body = body.to_string();
    for marker in [
        "file_uploaded",
        "business-marker",
        "cv1",
        "src_compact",
        "source-marker",
        "untrusted_external_content",
        "has_gaps",
        "some history unavailable",
    ] {
        assert!(body.contains(marker), "missing {marker}");
    }
    for marker in [
        "url_sha256",
        "schema_version",
        "private-conversation-marker",
        "private-source-hash-marker",
        "private-message-marker",
        "private-query-hash-marker",
        "private-response-hash-marker",
        "result_summary",
        "output_type",
        "contract_version",
    ] {
        assert!(!body.contains(marker), "leaked {marker}");
    }
}
