use super::*;

struct IdReadTools(RefCell<Vec<ToolCall>>);
#[async_trait(?Send)]
impl ToolSeam for IdReadTools {
    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        self.0.borrow_mut().push(call.clone());
        Ok(ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "observed UI".into(),
            image_data_url: None,
            document_preview: None,
        })
    }
}

#[tokio::test]
async fn model_ids_resolve_for_execution_without_rewriting_original_proposal() {
    for _expired in [false, true] {
        let broad = AgentScope {
            granted: vec![Capability::DesktopInspectUi],
            ..scope()
        };
        let sess = MemSession::default();
        let mut initial = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            broad.clone(),
            "2026-09-11T00:00:00Z",
        );
        initial.conversation.push(replayable_calls(
            "prior-call",
            "",
            vec![crate::chat::ToolCallRef {
                id: "prior-read".into(),
                name: "desktop_inspect_session".into(),
                arguments_json: "{}".into(),
            }],
        ));
        initial.conversation.push(ChatMessage::tool_result("prior-result", "prior-read", serde_json::json!({"ReadContext":{"DesktopSessionInspect":{
            "session":{"token":"session","snapshot_id":"server-snapshot","object_kind":"desktop_session"},
            "os":"macos"
        }}}).to_string()));
        *sess.inner.borrow_mut() = Some(initial);
        let input = r#"{"root_id":"s1","query":"Calendar"}"#;
        let requests = Rc::new(RefCell::new(vec![]));
        let model = ScriptModel {
            turns: RefCell::new(
                [
                    tool_use_args("inspect", "desktop_inspect_ui", input),
                    answer("done"),
                ]
                .into(),
            ),
            requests: requests.clone(),
        };
        let tools = IdReadTools(RefCell::new(vec![]));
        let registry = vec![read_tool(
            "desktop_inspect_ui",
            Capability::DesktopInspectUi,
        )];
        let clock = || "2026-09-11T00:00:00Z".to_string();
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));
        let result = run_agent_turn(
            &deps(&sess, &model, &tools, &registry, &clock),
            ClaimTurnParams {
                current_pdp_scope: broad,
                ..claim()
            },
            ChatMessage::text("user", ChatRole::User, "Find Calendar"),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(result, LoopOutcome::Answered("done".into()));
        let calls = tools.0.borrow();
        let args: serde_json::Value = serde_json::from_str(&calls[0].arguments_json).unwrap();
        assert_eq!(args["root"]["snapshot_id"], "server-snapshot");
        assert_eq!(args["root"]["token"], "session");
        let stored = sess.inner.borrow();
        let original = stored
            .as_ref()
            .unwrap()
            .conversation
            .iter()
            .flat_map(|m| &m.tool_calls)
            .find(|c| c.id == "inspect")
            .unwrap();
        assert_eq!(original.arguments_json, input);
    }
}

pub(super) fn ui_read_envelope(
    call: &ToolCall,
    output: &ToolRunOutput,
) -> Result<Option<desk_agent_protocol::data_lineage::DataEnvelope>, AgentError> {
    crate::model_message_labels::read_result_envelope(
        crate::ai_agent::ai_agent_provider_registry_ref(),
        call,
        output,
        crate::model_message_labels::ReadResultLabel {
            envelope_id: format!("result-{}", call.id),
            observation_id: format!("observation-{}", call.id),
            source_object_id: Some(format!("device:{}", call.id)),
            observed_at_unix_ms: 1789084800000,
        },
    )
    .map(Some)
}

struct DialogRead;
#[async_trait(?Send)]
impl ToolSeam for DialogRead {
    fn read_data_envelope(
        &self,
        call: &ToolCall,
        output: &ToolRunOutput,
    ) -> Result<Option<desk_agent_protocol::data_lineage::DataEnvelope>, AgentError> {
        ui_read_envelope(call, output)
    }
    async fn run_read(&self, _: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        let nodes: Vec<_> = (0..13).map(|i| {
            let token = format!("native-dialog-opaque-{i}");
            serde_json::json!({
                "object_ref":{"object_kind":"ui_element","token":token,"snapshot_id":"generation"},
                "element_id":token,"name":format!("Field {i}"),"role":"button","location":{"status":"unavailable"},
                "enabled":"enabled","is_protected":false,"supported_actions":["invoke"]
            })
        }).collect();
        Ok(ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Json,
            content: serde_json::json!({"ReadContext":{"DesktopUiInspect":{
                "application_token":"native-owner","adapter":{"kind":"macos_accessibility","version":"1"},
                "snapshot_id":"generation","truncated":false,"nodes":nodes
            }}}).to_string(),
            image_data_url: None,
            document_preview: None,
        })
    }
}

#[derive(Default)]
struct PreviewSink(Vec<String>);
impl TurnSink for PreviewSink {
    fn on_text_delta(&mut self, _: &str) {}
    fn on_tool_outcome_with_preview(
        &mut self,
        _: Option<&str>,
        call: &str,
        ok: bool,
        _: &str,
        preview: Option<Option<&str>>,
        _: Option<&str>,
        _: Option<desk_agent_protocol::agent_event::ToolStatus>,
        _: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    ) {
        if ok {
            assert!(
                preview
                    .flatten()
                    .is_some_and(|text| text.contains("e13 button"))
            );
            self.0.push(call.to_owned());
        }
    }
}

#[tokio::test]
async fn dialog_preview_uses_registered_aliases_before_first_delivery() {
    for fail in [false, true] {
        check_dialog_preview(fail).await;
    }
}

async fn check_dialog_preview(fail: bool) {
    let broad = AgentScope {
        granted: vec![Capability::DesktopInspectUi],
        ..scope()
    };
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            ["inspect", "again"]
                .into_iter()
                .map(|id| tool_use_args(id, "desktop_inspect_ui", r#"{"query":"Field"}"#))
                .chain([answer("done")])
                .collect(),
        ),
        requests: Rc::default(),
    };
    let registry = vec![read_tool(
        "desktop_inspect_ui",
        Capability::DesktopInspectUi,
    )];
    if fail {
        sess.fail_next_role.set(Some(ChatRole::Tool));
    }
    let mut sink = PreviewSink::default();
    let result = run_agent_turn(
        &deps(&sess, &model, &DialogRead, &registry, &|| {
            "2026-09-11T00:00:00Z".to_string()
        }),
        ClaimTurnParams {
            current_pdp_scope: broad,
            ..claim()
        },
        ChatMessage::text("user", ChatRole::User, "Find fields"),
        &mut sink,
    )
    .await;
    if fail {
        assert!(result.is_err());
        assert!(sink.0.is_empty());
        assert!(sess.fail_next_role.get().is_none());
        return;
    }
    assert_eq!(result.unwrap(), LoopOutcome::Answered("done".into()));
    assert_eq!(sink.0, ["inspect", "again"]);
    for call in ["inspect", "again"] {
        let saved = sess.saved_states.borrow();
        let mut results = saved
            .iter()
            .flat_map(|s| &s.conversation)
            .filter(|m| m.tool_call_id.as_deref() == Some(call));
        let first = results.next().unwrap();
        assert!(
            first.text.contains("native-dialog-opaque-0"),
            "{}",
            first.text
        );
        let Some(crate::chat::SentModelOutput::PreviewProjected(preview)) =
            &first.sent_model_output
        else {
            panic!("expected preview")
        };
        assert!(
            preview.contains("n=13 cut=0")
                && preview.contains("e13 button")
                && !preview.contains("native-dialog"),
            "{preview}"
        );
        assert!(first.is_tool_evidence());
        let requests = model.requests.borrow();
        let mut request = requests
            .iter()
            .find(|r| r.messages.iter().any(|m| m.message_id == first.message_id))
            .unwrap()
            .clone();
        let get_text = |request: &ModelRequest| {
            crate::ui_model_ids::project_request(request)
                .messages
                .into_iter()
                .find(|m| m.message_id == first.message_id)
                .unwrap()
                .text
        };
        let normal = get_text(&request);
        request.use_case = crate::model_profile::ModelUseCase::ContextCompression;
        let compression = get_text(&request);
        let mut exact = first.clone();
        crate::ui_model_ids::project_model_message(
            &mut exact,
            request.ui_references.as_ref(),
            &request.result_locators,
            crate::model_profile::ModelUseCase::Agent,
        );
        crate::ui_model_tree::exact_nodes(&mut exact, request.ui_references.as_ref());
        let data: serde_json::Value = serde_json::from_str(&exact.text).unwrap();
        assert_eq!(
            data["ReadContext"]["DesktopUiInspect"]["nodes"]
                .as_array()
                .unwrap()
                .len(),
            13
        );
        assert!(!exact.text.contains("native-dialog"));
        for body in [&normal, &compression] {
            assert!(
                body.contains("n=13 cut=0") && body.contains("e13 button"),
                "{body}"
            );
            assert!(!body.contains("native-dialog") && !body.contains("DesktopUiInspect"));
            assert!(body.len() < exact.text.len());
        }
        eprintln!(
            "synthetic UI result bytes, preview {}, normal {}, compression {}, exact {}",
            preview.len(),
            normal.len(),
            compression.len(),
            exact.text.len()
        );
        let frozen = results
            .next_back()
            .unwrap()
            .sent_model_output
            .as_ref()
            .unwrap();
        assert!(frozen.is_frozen());
        assert!(frozen.projected_text().unwrap().contains("e13 button"));
    }
}
