use super::*;
use desk_agent_protocol::computer_use::FileDirectoryResolveOutput;
use desk_utils::error::DeskErrorCode;

struct RefusedDirectory {
    error: AgentError,
    selected: bool,
}

#[async_trait(?Send)]
impl ToolSeam for RefusedDirectory {
    async fn request_devices(
        &self,
        _: &PersistedAgentSession,
    ) -> Result<Vec<crate::request_devices::RequestDevice>, AgentError> {
        Ok(vec![crate::request_devices::RequestDevice {
            native_readiness: None,
            read_target: None,
            ready_provider_ids: vec![],
            approved_read_tools: vec![],
            target_ref: "device".into(),
            name: None,
            platform: Some("macos"),
            online: true,
            ready_capabilities: vec![Capability::FileMetadataRead],
        }])
    }

    async fn run_read(&self, _: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        panic!("directory resolution must not dispatch a file read")
    }

    async fn resolve_directory_candidate(
        &self,
        _: &str,
    ) -> Result<FileDirectoryResolveOutput, AgentError> {
        assert!(!self.selected);
        Err(self.error.clone())
    }

    async fn resolve_request_device_directory(
        &self,
        _: &PersistedAgentSession,
        target: &str,
        _: &str,
    ) -> Result<(String, FileDirectoryResolveOutput), AgentError> {
        assert!(self.selected);
        assert_eq!(target, "device");
        Err(self.error.clone())
    }
}

#[tokio::test]
async fn directory_privacy_errors_reach_next_model_call_as_fixed_guidance() {
    for selected in [false, true] {
        for (code, kind) in [
            (
                DeskErrorCode::MAC_PRIVACY_PROMPT_PENDING,
                AgentErrorKind::Timeout,
            ),
            (
                DeskErrorCode::MAC_PRIVACY_ACCESS_DENIED,
                AgentErrorKind::PermissionDenied,
            ),
        ] {
            let sess = MemSession::default();
            let mut initial = PersistedAgentSession::new(
                "conv",
                "actor",
                "device",
                1,
                scope(),
                "2026-06-20T00:00:00Z",
            );
            initial.adopt_client_metadata(
                Some("client"),
                crate::session::AgentSessionSurface::AiAgent,
            );
            initial.latest_input_seq = 1;
            initial.input_revision = 1;
            let mut args = serde_json::json!({"path":"/tmp/work","purpose":"create a report"});
            let registry = crate::directory_tools::registry();
            if selected {
                initial
                    .bind_agent_request_targets(vec!["device".into()])
                    .unwrap();
                args["target_ref"] = "device".into();
            }
            *sess.inner.borrow_mut() = Some(initial);
            let request = tool_use_args(
                "directory-call",
                crate::directory_tools::REQUEST_DIRECTORY,
                &args.to_string(),
            );
            let model = ScriptModel {
                turns: RefCell::new([request, answer("done")].into()),
                requests: Rc::default(),
            };
            let tools = RefusedDirectory {
                error: AgentError {
                    kind,
                    message: "invalid argument from device: PRIVATE".into(),
                    safe_for_model: true,
                    retryable: false,
                    error_code: Some(code.code()),
                },
                selected,
            };
            let clock = || "2026-06-20T00:00:01Z".to_owned();
            let dependencies = deps(&sess, &model, &tools, &registry, &clock);
            let mut sink = crate::stream::StreamingTurnSink::new(|_| (), "directory-turn");
            run_agent_turn(
                &dependencies,
                claim(),
                ChatMessage::text("u", ChatRole::User, "create a report"),
                &mut sink,
            )
            .await
            .unwrap();
            let expected = format!(
                "tool error: {}",
                crate::device_privacy_prompt::directory_message(Some(code.code()))
                    .unwrap()
                    .model
            );
            let requests = model.requests.borrow();
            assert_eq!(requests.len(), 2);
            let result = requests[1]
                .messages
                .iter()
                .find(|m| m.role == ChatRole::Tool)
                .unwrap();
            assert_eq!(
                result.text,
                expected,
                "selected={selected} code={}",
                code.code()
            );
        }
    }
}
