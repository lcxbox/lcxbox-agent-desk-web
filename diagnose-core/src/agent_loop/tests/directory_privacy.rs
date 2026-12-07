use super::*;
use desk_agent_protocol::computer_use::{FileDirectoryResolveOutput, FileDirectoryResolveParams};
use desk_utils::error::DeskErrorCode;

struct RefusedDirectory {
    error: AgentError,
    selected: bool,
    target: FileDirectoryResolveParams,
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
        target: &FileDirectoryResolveParams,
    ) -> Result<FileDirectoryResolveOutput, AgentError> {
        assert_eq!(target, &self.target);
        assert!(!self.selected);
        Err(self.error.clone())
    }

    async fn resolve_request_device_directory(
        &self,
        _: &PersistedAgentSession,
        target: &str,
        candidate: &FileDirectoryResolveParams,
    ) -> Result<(String, FileDirectoryResolveOutput), AgentError> {
        assert_eq!(candidate, &self.target);
        assert!(self.selected);
        assert_eq!(target, "device");
        Err(self.error.clone())
    }
}

#[tokio::test]
async fn directory_privacy_errors_reach_next_model_call_as_fixed_guidance() {
    for (selected, child) in [(false, false), (true, false), (false, true), (true, true)] {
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
            let target = if child {
                let root =
                    crate::file_model_input::tests::approve_directory(&mut initial, "root-grant");
                crate::file_handles::tests::list(&mut initial, "list", &root, "root-grant");
                initial
                    .conversation
                    .iter_mut()
                    .find(|m| m.message_id == "assistant-list")
                    .unwrap()
                    .replay_disposition = tool_meta().replay;
                args.as_object_mut().unwrap().remove("path");
                args["directory"] = "d2".into();
                FileDirectoryResolveParams::Child {
                    parent: root,
                    parent_path: "/private/tmp/root-grant".into(),
                    name: "child".into(),
                }
            } else {
                "/tmp/work".into()
            };
            let before = initial.file_scope.clone();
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
                target,
            };
            let clock = || "2026-06-20T00:00:01Z".to_owned();
            let dependencies = deps(&sess, &model, &tools, &registry, &clock);
            let mut sink = crate::stream::StreamingTurnSink::new(|_| (), "directory-turn");
            run_agent_turn(
                &dependencies,
                claim(),
                crate::model_message_labels::model_bound_user_message(
                    "u".into(),
                    "create a report".into(),
                    desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                        connection_id: "test".into(),
                        connection_revision: 1,
                        model_id: "test".into(),
                        profile_revision: 1,
                    },
                )
                .unwrap(),
                &mut sink,
            )
            .await
            .unwrap();
            assert_eq!(sess.inner.borrow().as_ref().unwrap().file_scope, before);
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
                .rev()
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
