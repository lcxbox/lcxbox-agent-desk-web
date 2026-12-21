use super::*;
use crate::approval_delegation::ApprovalDelegation;
use crate::approval_egress::authorize_permission_review_egress;
use crate::approval_review::{
    ApprovalAuthorityFact, ApprovalAuthorityStatus, ApprovalInputKind, ApprovalSource,
    PermissionReviewInput, permission_review_candidate,
};
use crate::command_confirmation::{CommandPolicyContext, DeviceExecSandbox, test_policy};
use crate::dynamic_run::{
    GrantRequestItem, PERMISSION_REQUEST_SCHEMA_VERSION, PermissionRequest, PermissionRequestState,
};
use desk_agent_protocol::capability_grant::CapabilityRiskTier;
use desk_agent_protocol::capability_provider::CapabilityEffect;
use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
use desk_agent_protocol::data_lineage::{
    ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance, DestinationIdentity,
    RetentionBoundary, Sensitivity,
};
use desk_agent_protocol::exec::{
    COMMAND_DRAFT_SCHEMA_VERSION, ExecIdentity, ExecSandboxMode, ExecSandboxSupport,
};

struct AliasAndReadTools {
    calls: Rc<RefCell<Vec<(String, String)>>>,
}

#[async_trait(?Send)]
impl ToolSeam for AliasAndReadTools {
    async fn request_devices(
        &self,
        _: &PersistedAgentSession,
    ) -> Result<Vec<crate::request_devices::RequestDevice>, AgentError> {
        let providers = crate::ai_agent::ai_agent_provider_registry();
        let read_file_provider = providers
            .capability_for_tool("read_text_file")
            .and_then(|cap| providers.provider_for_capability(&cap.wire.capability_id))
            .map(|p| p.wire.provider_id.clone())
            .unwrap_or_default();
        Ok(vec![crate::request_devices::RequestDevice {
            native_readiness: None,
            read_target: None,
            ready_provider_ids: vec![
                crate::ai_agent::SYSTEM_INFO_CAPABILITY_ID.into(),
                read_file_provider,
            ],
            approved_read_tools: vec!["read_system_info".into(), "read_text_file".into()],
            target_ref: "device".into(),
            name: Some("Workstation Mac".into()),
            platform: Some("macos"),
            online: true,
            ready_capabilities: vec![
                Capability::SystemInfo,
                Capability::FileMetadataRead,
                Capability::FileContentRead,
            ],
        }])
    }

    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        self.calls
            .borrow_mut()
            .push((call.name.clone(), call.arguments_json.clone()));
        Ok(ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: serde_json::json!({"ok": true}).to_string(),
            image_data_url: None,
            document_preview: None,
        })
    }

    async fn run_request_device_read(
        &self,
        _: &PersistedAgentSession,
        call: &ToolCall,
    ) -> Result<crate::seam::ReadOutcome, AgentError> {
        let (target, _) = crate::request_devices::selected_read(call)?;
        self.calls.borrow_mut().push((call.name.clone(), target));
        Ok(crate::seam::ReadOutcome::Completed {
            output: ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Text,
                content: serde_json::json!({"os": "macOS 15"}).to_string(),
                image_data_url: None,
                document_preview: None,
            },
            ok: true,
            data_envelope: None,
            event_id: None,
            background_task: None,
        })
    }
}

#[derive(Default)]
struct RecordingSink {
    started: Vec<(String, String)>,
}

impl TurnSink for RecordingSink {
    fn on_text_delta(&mut self, _delta: &str) {}

    fn on_tool_started(&mut self, tool_name: &str, _call_id: &str, arguments_json: &str) {
        self.started
            .push((tool_name.to_owned(), arguments_json.to_owned()));
    }
}

fn test_envelope(message: &ChatMessage) -> DataEnvelope {
    let bytes = crate::model_egress::message_content_bytes(message).unwrap();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: format!("env-{}", message.message_id),
        content: ContentRef::ImmutableBlob {
            blob_id: format!("blob-{}", message.message_id),
            sha256: digest,
            size_bytes: bytes.len() as u64,
            media_type: "text/plain".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "test-owner".into(),
            source_tool_name: "test-message".into(),
            source_object_id: None,
            source_envelope_ids: vec![],
        },
        sensitivity: Sensitivity::UserContent,
        allowed_destinations: vec![],
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: true,
        },
    }
}

fn home_only_policy(session: &PersistedAgentSession) -> CommandPolicyContext {
    let mut policy = test_policy();
    policy.actor_id = session.actor_id.clone();
    policy.target_device_id = session.device_id.clone();
    policy.directory_grants =
        crate::file_scope::TrustedDirectoryGrants::from_session(session, &session.device_id, 1);
    policy.exec_sandbox = DeviceExecSandbox::for_test(
        ExecSandboxSupport::Supported,
        ExecIdentity {
            elevated: false,
            system: false,
            root: false,
        },
        "macos",
    )
    .with_user_home("/Users/alice");
    policy
}

#[test]
fn p1_alias_candidates_and_zero_write_root_sandbox_fit_small_stacks() {
    for stack in [1024 * 1024, 2 * 1024 * 1024] {
        std::thread::Builder::new()
            .stack_size(stack)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(Box::pin(async {
                        let store = MemSession {
                            data_access: Some(crate::ai_agent::data_access::AgentDataToolAccess {
                                settings: Default::default(),
                                policy_revision: 1,
                                memory_state_generation: 1,
                                control_generation: 1,
                            }),
                            ..Default::default()
                        };
                        let mut params = claim();
                        params.current_pdp_scope.granted = vec![
                            Capability::SystemInfo,
                            Capability::FileMetadataRead,
                            Capability::FileContentRead,
                        ];
                        let mut session = PersistedAgentSession::new(
                            &params.conversation_id,
                            &params.actor_id,
                            &params.device_id,
                            params.policy_revision,
                            params.current_pdp_scope.clone(),
                            &params.now,
                        );
                        session.adopt_client_metadata(
                            None,
                            crate::session::AgentSessionSurface::AiAgent,
                        );
                        session.latest_input_seq = 1;
                        session.input_revision = 1;
                        session.focus_epoch.input_revision = 1;
                        session.capability_disclosure.focus_input_revision = 1;
                        session
                            .bind_agent_request_targets(vec![params.device_id.clone()])
                            .unwrap();

                        // Approve the home directory on the device and list one file under it.
                        let subject = session
                            .file_scope_subject(
                                &params.actor_id,
                                &params.device_id,
                                &params.conversation_id,
                            )
                            .unwrap();
                        let home_ref = ObjectRef {
                            token: "home-dir-tok".into(),
                            object_kind: ObjectKind::Directory,
                            snapshot_id: "snap-home".into(),
                            expires_at: "2099-01-01T00:00:00Z".into(),
                        };
                        let grant_now =
                            desk_utils::datetime::parse_rfc3339("2026-11-17T00:00:00Z")
                                .map(desk_utils::datetime::unix_millis)
                                .unwrap() as u64;
                        let rev = session.file_scope.revision();
                        session
                            .file_scope
                            .propose(
                                &subject,
                                rev,
                                crate::file_scope::DirectoryProposal {
                                    request_id: "home-grant".into(),
                                    requested_path: "/Users/alice".into(),
                                    canonical_path: "/Users/alice".into(),
                                    directory: home_ref.clone(),
                                    purpose: "inspect home".into(),
                                    source: crate::file_scope::DirectoryConsentSource::ModelProposal,
                                    source_directory_handle: None,
                                },
                                grant_now,
                            )
                            .unwrap();
                        session
                            .file_scope
                            .decide(&subject, rev + 1, "home-grant", true, grant_now)
                            .unwrap();
                        crate::file_handles::tests::observed(
                            &mut session,
                            "inspect_files",
                            "list-home",
                            serde_json::json!({"target_ref": "device"}),
                            serde_json::json!({
                                "target_ref": "device",
                                "directory_request_id": "home-grant"
                            }),
                            serde_json::json!(desk_agent_protocol::OperationOutput::ReadContext(
                                desk_agent_protocol::ReadContextOutput::FileMetadataInspect(
                                    desk_agent_protocol::computer_use::FileMetadataInspectOutput {
                                        snapshot_id: "page".into(),
                                        entries: vec![
                                            desk_agent_protocol::computer_use::FileMetadataProjection {
                                                display_name: "root".into(),
                                                is_directory: true,
                                                byte_len: None,
                                                modified_at: None,
                                                object_ref: home_ref.clone(),
                                            }
                                        ],
                                        directory_entries: vec![
                                            desk_agent_protocol::computer_use::DirectoryEntryProjection {
                                                display_name: "notes.txt".into(),
                                                exact_name: Some("notes.txt".into()),
                                                relative_path: None,
                                                is_directory: false,
                                                byte_len: None,
                                                modified_at: None,
                                                object_ref: Some(ObjectRef {
                                                    token: "file-list-home".into(),
                                                    object_kind: ObjectKind::File,
                                                    snapshot_id: "epoch".into(),
                                                    expires_at: "2099-01-01T00:00:00Z".into(),
                                                }),
                                                parent_snapshot_id: "snap-home".into(),
                                            }
                                        ],
                                        truncated: false,
                                        next_cursor: None,
                                        pagination_id: None,
                                        pagination_consistency: None,
                                    }
                                )
                            )),
                        );
                        session
                            .conversation
                            .iter_mut()
                            .find(|m| m.message_id == "assistant-list-home")
                            .unwrap()
                            .replay_disposition = tool_meta().replay;
                        *store.inner.borrow_mut() = Some(session);

                        let model = ScriptModel {
                            turns: RefCell::new(
                                [
                                    ModelTurn {
                                        text: String::new(),
                                        tool_calls: vec![
                                            ToolCall {
                                                id: "call-alias".into(),
                                                name: "read_system_info".into(),
                                                arguments_json: serde_json::json!({
                                                    "target_ref": "dev1"
                                                })
                                                .to_string(),
                                            },
                                            ToolCall {
                                                id: "call-bad-file".into(),
                                                name: "read_text_file".into(),
                                                arguments_json: serde_json::json!({
                                                    "target_ref": "dev1",
                                                    "file": "null"
                                                })
                                                .to_string(),
                                            },
                                        ],
                                        stop_reason: StopReason::ToolUse,
                                        usage: Default::default(),
                                        provider_meta: tool_meta(),
                                    },
                                    answer("checked device alias and candidates"),
                                ]
                                .into(),
                            ),
                            requests: Rc::new(RefCell::new(Vec::new())),
                        };
                        let calls = Rc::new(RefCell::new(Vec::new()));
                        let tools = AliasAndReadTools {
                            calls: calls.clone(),
                        };
                        let mut registry = crate::read_tools::read_tool_registry()
                            .into_iter()
                            .filter(|tool| tool.name() == "read_system_info")
                            .collect::<Vec<_>>();
                        let read_text_file = crate::ai_agent::ai_agent_provider_registry()
                            .capability_for_tool("read_text_file")
                            .unwrap()
                            .registered_tool();
                        registry.push(read_text_file);
                        let clock = || "2026-11-17T00:00:01Z".into();
                        let mut sink = RecordingSink::default();
                        let mut user = ChatMessage::text(
                            "owner-input",
                            ChatRole::User,
                            "Check files and run a build",
                        );
                        user.data_envelope = Some(test_envelope(&user));
                        let outcome = run_agent_turn(
                            &deps(&store, &model, &tools, &registry, &clock),
                            params,
                            user,
                            &mut sink,
                        )
                        .await
                        .unwrap();
                        assert_eq!(
                            outcome,
                            LoopOutcome::Answered("checked device alias and candidates".into())
                        );

                        // 1. DisplaySink formatted live ToolStarted with display name.
                        assert!(
                            sink.started.iter().any(|(name, args)| {
                                name == "read_system_info" && args.contains("Workstation Mac")
                            }),
                            "DisplaySink must format target_ref as display name: {:?} (reqs: {:?})",
                            sink.started,
                            model.requests.borrow().get(1).map(|r| &r.messages)
                        );

                        // 2. Lenient normalization resolved dev1 -> real device ref for dispatch.
                        assert!(calls.borrow().iter().any(|(name, target)| {
                            name == "read_system_info" && target == "device"
                        }));

                        // 3. Invalid "null" file handle returned candidate guidance with f1.
                        let persisted = store.inner.borrow().clone().unwrap();
                        let requests = model.requests.borrow();
                        assert_eq!(requests.len(), 2);
                        let bad_result = requests[1]
                            .messages
                            .iter()
                            .find(|m| m.tool_call_id.as_deref() == Some("call-bad-file"))
                            .expect("schema/preflight error tool result");
                        assert_eq!(bad_result.tool_ok, Some(false));
                        assert!(
                            bad_result.text.contains("Delivered candidates:")
                                && bad_result.text.contains("\"f1\""),
                            "expected delivered candidate f1 in error: {}\nhas_f1={}\ndelivered={:?}\nfile_res={:?}",
                            bad_result.text,
                            persisted.ui_references.files.has_file_alias("f1"),
                            persisted.delivered_handles,
                            crate::file_handles::file(&persisted, "f1", "device", grant_now + 1000)
                        );

                        // 4. Zero-write-root sandbox confirmation + ReviewModelView + pre-egress.
                        let encoded = persisted.encode_json_for_storage().unwrap();
                        let reopened = PersistedAgentSession::decode_boxed_json(&encoded).unwrap();
                        assert!(
                            reopened
                                .delivered_handles
                                .entries
                                .iter()
                                .any(|entry| entry.handle == "f1"),
                            "delivered handle f1 must survive persistence: {:?}",
                            reopened.delivered_handles
                        );
                        let mut device_session = crate::ai_agent::test_support::personal_session(
                            &reopened.actor_id,
                            "cmd-conv",
                            "device",
                        );
                        device_session.latest_input_seq = 1;
                        device_session.input_revision = 1;
                        let cmd_subject = device_session
                            .file_scope_subject(&device_session.actor_id, "device", "cmd-conv")
                            .unwrap();
                        let rev = device_session.file_scope.revision();
                        device_session
                            .file_scope
                            .propose(
                                &cmd_subject,
                                rev,
                                crate::file_scope::DirectoryProposal {
                                    request_id: "home-grant".into(),
                                    requested_path: "/Users/alice".into(),
                                    canonical_path: "/Users/alice".into(),
                                    directory: home_ref,
                                    purpose: "inspect home".into(),
                                    source: crate::file_scope::DirectoryConsentSource::ModelProposal,
                                    source_directory_handle: None,
                                },
                                1,
                            )
                            .unwrap();
                        device_session
                            .file_scope
                            .decide(&cmd_subject, rev + 1, "home-grant", true, 1)
                            .unwrap();
                        let canonical = serde_json::json!({
                            "schema_version": COMMAND_DRAFT_SCHEMA_VERSION,
                            "shell": "bash",
                            "command": "find ~/ai-check -maxdepth 1",
                            "timeout_ms": 5000
                        })
                        .to_string();
                        let confirmation = home_only_policy(&device_session)
                            .prepare(&canonical, 1)
                            .expect("home-only grant strips protected root into zero-write-root sandbox");
                        assert_eq!(confirmation.sandbox.mode, ExecSandboxMode::Sandboxed);
                        assert!(confirmation.plan.snapshot_roots.is_empty());

                        // Run ReviewModelView + pre-egress authorization on the zero-write-root card.
                        let now_unix_ms =
                            desk_utils::datetime::parse_rfc3339("2026-11-17T00:00:10Z")
                                .map(desk_utils::datetime::unix_millis)
                                .unwrap() as u64;
                        let destination = DestinationIdentity::Model {
                            connection_id: "review-conn".into(),
                            connection_revision: 1,
                            model_id: "review-model".into(),
                            profile_revision: 1,
                        };
                        let delegation = ApprovalDelegation::new(
                            "delegation".into(),
                            device_session.conversation_id.clone(),
                            device_session.actor_id.clone(),
                            device_session.device_id.clone(),
                            "owner-open".into(),
                            1,
                        )
                        .unwrap();
                        let mut cmd_user = ChatMessage::text(
                            "cmd-user",
                            ChatRole::User,
                            "List files in ~/ai-check",
                        );
                        cmd_user.data_envelope = Some(test_envelope(&cmd_user));
                        let mut cmd_call = ChatMessage::agent_tool_calls(
                            "assistant-cmd",
                            "",
                            vec![ToolCallRef {
                                id: "call-cmd".into(),
                                name: crate::exec_tools::EXEC_TOOL_NAME.into(),
                                arguments_json: canonical.clone(),
                            }],
                        );
                        cmd_call.data_envelope = Some(test_envelope(&cmd_call));
                        device_session.conversation.extend([cmd_user, cmd_call]);
                        let request = PermissionRequest {
                            input_source: None,
                            schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
                            request_id: "req-cmd".into(),
                            input_revision: device_session.input_revision,
                            state: PermissionRequestState::Pending,
                            items: vec![GrantRequestItem {
                                item_id: "call-cmd".into(),
                                provider_id: "manager.exec".into(),
                                tool_name: crate::exec_tools::EXEC_TOOL_NAME.into(),
                                expected_effect: CapabilityEffect::ExecuteCommand,
                                resource_scope: confirmation.resource_scope().unwrap(),
                                operation_scope: vec!["exec_command".into()],
                                export_destinations: vec![],
                                canonical_input_json: Some(canonical.clone()),
                                canonical_input_digest_sha256: Some(format!(
                                    "{:x}",
                                    Sha256::digest(canonical.as_bytes())
                                )),
                                command_confirmation: Some(confirmation),
                                selected_device_target: None,
                                launch_confirmation: None,
                                skill_materialize_confirmation: None,
                                suggested_max_uses: 1,
                                reason: "List files in ~/ai-check".into(),
                            }],
                            created_at: "2026-11-17T00:00:05Z".into(),
                            group: None,
                        };
                        device_session
                            .add_permission_request(request.clone())
                            .unwrap();
                        let descriptor = serde_json::json!({
                            "tool_name": "exec_command",
                            "provider_id": "manager.exec",
                            "description": "exec",
                            "effect": "mutating",
                            "risk_tier": "r3"
                        })
                        .to_string();
                        let candidate = permission_review_candidate(PermissionReviewInput {
                            session: &device_session,
                            request: &request,
                            item_id: "call-cmd",
                            delegation: &delegation,
                            goal: None,
                            descriptor_json: &descriptor,
                            risk: CapabilityRiskTier::R3,
                            input_kind: ApprovalInputKind::ExactCall,
                            current_authority: vec![ApprovalAuthorityFact {
                                source: ApprovalSource::PermissionItem {
                                    request_id: "req-cmd".into(),
                                    item_id: "call-cmd".into(),
                                },
                                status: ApprovalAuthorityStatus::Pending,
                                decision_event_id: None,
                                active_grant_ids: vec![],
                                dispatch_ids: vec![],
                            }],
                            now_unix_ms,
                        })
                        .unwrap();
                        let authorized = authorize_permission_review_egress(
                            &candidate,
                            &device_session,
                            &request,
                            None,
                            &delegation,
                            &destination,
                            now_unix_ms,
                            &[],
                        )
                        .unwrap();
                        let view =
                            crate::approval_review::ReviewModelView::from_candidate(&candidate)
                                .unwrap();
                        let view_json = serde_json::to_value(&view).unwrap();
                        assert!(
                            view_json["action_json"]
                                .as_str()
                                .unwrap()
                                .contains("\"writable_roots\":[]")
                        );
                        assert!(authorized.prompt.contains("writable_roots"));
                        assert!(!authorized.prompt.contains("/Users/alice"));
                    }));
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
