use super::*;
use crate::dynamic_run::PermissionRequestState;
use crate::provider_registry::TargetBinding;
use crate::seam::ToolRunOutput;
use desk_agent_protocol::AgentScope;
use desk_agent_protocol::capability_grant::CapabilityRiskTier;
use serde_json::{Value, json};

const NOW: &str = "2026-11-06T00:00:00Z";

struct NoDeviceCommands;

#[async_trait::async_trait(?Send)]
impl ToolSeam for NoDeviceCommands {
    async fn run_read(&self, _: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        unreachable!("planning a permission cannot run a tool")
    }
}

struct OriginalReads(Option<crate::input_read_context::ReadContextSelection>);

#[async_trait::async_trait(?Send)]
impl ToolSeam for OriginalReads {
    fn original_read_context(&self) -> Option<&crate::input_read_context::ReadContextSelection> {
        self.0.as_ref()
    }

    async fn run_read(&self, _: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        unreachable!("planning a permission cannot run a tool")
    }
}

fn session() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "run",
        "owner",
        "",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        NOW,
    );
    session.surface = crate::session::AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session
        .bind_agent_request_targets(vec!["a".into(), "b".into()])
        .unwrap();
    session
}

fn device(reference: &str, ready_provider_ids: Vec<String>) -> RequestDevice {
    RequestDevice {
        native_readiness: None,
        read_target: Some(SelectedDeviceTarget {
            device_id: reference.into(),
            target_ref: reference.into(),
            connection_id: format!("connection-{reference}"),
            readiness_revision: 1,
        }),
        ready_provider_ids,
        approved_read_tools: vec![],
        target_ref: reference.into(),
        name: None,
        platform: None,
        online: true,
        ready_capabilities: vec![],
    }
}

fn tool(name: &str, input: Value) -> ToolCall {
    ToolCall {
        id: "call".into(),
        name: name.into(),
        arguments_json: input.to_string(),
    }
}

fn proposal(name: &str, reference: &str, input: Value) -> ToolCall {
    tool(
        REQUEST_CAPABILITY_GRANTS_TOOL_NAME,
        json!({
            "target_ref": reference,
            "items": [{
                "item_id": "item", "tool_name": name, "exact_input": input,
                "reason": "Read the selected device for the owner's task",
                "suggested_max_uses": 1
            }]
        }),
    )
}

#[tokio::test]
async fn selected_file_reads_project_and_plan_only_on_the_directory_device() {
    use crate::{
        conversation_key::{AgentConversationScope, derive_agent_conversation_key},
        file_scope::*,
    };
    use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let mut session = session();
    session.conversation_id =
        derive_agent_conversation_key("owner", AgentConversationScope::Personal, "file-input");
    session.adopt_client_metadata(
        Some("file-input"),
        crate::session::AgentSessionSurface::AiAgent,
    );
    let subject = session
        .file_scope_subject("owner", "a", &session.conversation_id)
        .unwrap();
    let input = crate::model_message_labels::model_bound_user_message(
        "owner-input".into(),
        "Read the chosen directory".into(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "connection".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    session.conversation.push(input);
    let roots = vec!["inspect_files", "search_text_files", "read_text_file"]
        .into_iter()
        .map(|name| {
            registry
                .capability_for_tool(name)
                .unwrap()
                .wire
                .capability_id
                .clone()
        })
        .collect::<Vec<_>>();
    let devices = [device("a", roots.clone()), device("b", roots)];
    assert!(read_tools(&devices, &session, registry, true, None).is_empty());
    session
        .file_scope
        .propose(
            &subject,
            0,
            DirectoryProposal {
                source_directory_handle: None,
                request_id: "root".into(),
                requested_path: "/work".into(),
                canonical_path: "/work".into(),
                purpose: "Read the chosen directory".into(),
                source: DirectoryConsentSource::OwnerSelection,
                directory: ObjectRef {
                    token: "dir-token".into(),
                    snapshot_id: "dir-snapshot".into(),
                    object_kind: ObjectKind::Directory,
                    expires_at: String::new(),
                },
            },
            1,
        )
        .unwrap();
    session
        .file_scope
        .decide(&subject, 1, "root", true, 1)
        .unwrap();
    let inferred = infer_single_target(
        &tool("inspect_files", json!({"directory_request_id":"root"})),
        &session,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&inferred.arguments_json).unwrap()["target_ref"],
        "a"
    );
    assert!(
        infer_single_target(
            &tool(
                "inspect_files",
                json!({"target_ref":"b","directory_request_id":"root"})
            ),
            &session
        )
        .is_err()
    );
    let reads = read_tools(&devices, &session, registry, true, None);
    assert_eq!(reads.len(), 3);
    assert!(
        reads
            .iter()
            .all(|(tool, callable)| has_target_selector(&tool.spec) && *callable)
    );
    assert!(read_tools(&devices[1..], &session, registry, true, None).is_empty());
    session.observe_references().unwrap();
    let name = crate::tool_names::READ_TEXT_FILE;
    let resolve = |args| {
        crate::ui_model_ids::resolve_session_call_with_context(&tool(name, args), &session, 1, None)
    };
    let read = resolve(json!({"directory":"d1","relative_path":"a.txt"})).unwrap();
    let native: Value = serde_json::from_str(&read.arguments_json).unwrap();
    assert_eq!(native["target_ref"], "a");
    assert_eq!(native["directory_request_id"], "root");
    assert!(resolve(json!({"directory":"d1","relative_path":"a.txt","target_ref":"b"})).is_err());
    for invalid in [
        json!({"file":"f999"}),
        json!({"directory":"d999","relative_path":"a.txt"}),
    ] {
        let error = resolve(invalid).unwrap_err();
        assert!(error.message.contains("file handle"), "{error:?}");
        assert!(!error.message.contains("target_ref"));
    }

    let mut request =
        crate::seam::ModelRequest::text_only(vec![], crate::prompt::ResponseFormatSpec::None);
    request.use_case = crate::model_profile::ModelUseCase::Agent;
    request.tools = reads.iter().map(|(tool, _)| tool.spec.clone()).collect();
    let alias = session.ui_references.ensure_device_alias("a").unwrap();
    request.ui_references = Some(session.ui_references.clone());
    for spec in crate::ui_model_ids::project_request(&request).tools {
        assert!(!has_target_selector(&spec), "{}", spec.name);
    }
    let original = crate::chat::ModelTurn {
        tool_calls: vec![tool(
            name,
            json!({"directory":"d1","relative_path":"a.txt","target_ref":alias}),
        )],
        ..Default::default()
    };
    let mut manager = original.clone();
    crate::model_input::lenient::normalize_model_turn(&mut manager, &request);
    let mut signal = original;
    crate::model_input::lenient::AgentTurnIngress::capture(&request)
        .unwrap()
        .apply(&mut signal);
    for turn in [manager, signal] {
        let args: Value = serde_json::from_str(&turn.tool_calls[0].arguments_json).unwrap();
        assert_eq!(args["target_ref"], "a");
    }
    for (target_ref, allowed) in [("a", true), ("b", false)] {
        let request = plan_device_permission(
            &NoDeviceCommands,
            Some(registry),
            Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
            &session,
            &devices,
            &reads,
            &proposal(
                "inspect_files",
                target_ref,
                json!({"directory_request_id":"root"}),
            ),
            "file-read",
            NOW,
        )
        .await
        .unwrap();
        assert_eq!(request.is_ok(), allowed, "{request:?}");
        if let Ok(request) = request {
            request.validate().unwrap();
            assert_eq!(
                request.selected_device_target(),
                devices[0].read_target.as_ref()
            );
        }
    }
}

#[tokio::test]
async fn every_request_device_read_projects_parses_and_keeps_its_exact_target() {
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    for descriptor in registry
        .providers()
        .flat_map(|p| &p.capabilities)
        .filter(|d| d.target_binding == TargetBinding::RequestDevice)
    {
        let name = descriptor.wire.tool_name.as_str();
        if matches!(
            name,
            crate::command_confirmation::COMMAND_TOOL | "read_terminal_output"
        ) || crate::file_model_input::is_read(name)
            || selected_action_descriptor(descriptor)
        {
            continue;
        }
        let args = match name {
            "read_system_info"
            | "read_network_ports"
            | "read_container_list"
            | "inspect_desktop_session"
            | "inspect_live_document"
            | "inspect_live_spreadsheet"
            | "inspect_live_presentation"
            | "read_current_screen" => json!({}),
            "read_process_list" | "read_service_status" | "list_applications" => {
                json!({"allow_unfiltered":true})
            }
            "inspect_desktop_ui" => json!({"query":"Calendar"}),
            _ => panic!("{name}: provide a native call fixture for the new selected tool"),
        };
        assert!(selected_read_descriptor(descriptor), "{name}");
        assert!(
            !has_target_selector(&descriptor.tool_spec),
            "{name}: selector conflicts with native schema"
        );
        let mut session = session();
        let mut devices = [
            device("a", vec![descriptor.wire.capability_id.clone()]),
            device("b", vec![]),
        ];
        if name == "inspect_desktop_ui" {
            use desk_agent_protocol::computer_use::*;
            let legacy = read_tools(&devices, &session, registry, true, None);
            assert!(
                legacy[0].0.spec.parameters_schema["properties"]
                    .get("wait")
                    .is_none()
            );
            let mut legacy_spec = legacy[0].0.spec.clone();
            crate::ui_model_ids::project_tool(&mut legacy_spec);
            assert!(
                legacy_spec.parameters_schema["properties"]
                    .get("wait")
                    .is_none()
            );
            assert!(!legacy_spec.description.contains("wait="));
            devices[0].native_readiness = Some(ComputerUseReadiness {
                schema_version: COMPUTER_USE_SCHEMA_VERSION,
                revision: 1,
                observed_at: NOW.into(),
                expires_at: "2026-11-06T00:01:00Z".into(),
                server_api_version: 1,
                os: "macos".into(),
                interactive_user_home: None,
                interactive_session_incarnation: "worker".into(),
                local_ceiling_revision: 1,
                unattended_command_execution: false,
                exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                exec_identity: desk_agent_protocol::exec::ExecIdentity {
                    elevated: false,
                    system: false,
                    root: false,
                },
                capabilities: vec![ComputerUseCapabilityReadiness {
                    capability: Capability::DesktopUiInspect,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::MacosAccessibility,
                        version: "1".into(),
                    },
                    supported: true,
                    ready: true,
                    reason: None,
                }],
                context_references: vec![ComputerUseContextReference {
                    capability: Capability::DesktopUiInspect,
                    object_ref: ObjectRef {
                        object_kind: ObjectKind::DesktopSession,
                        token: "desktop".into(),
                        snapshot_id: "identity".into(),
                        expires_at: String::new(),
                    },
                }],
            });
        }
        let original = crate::input_read_context::live_read::target_kind(name).map(|(_, kind)| {
            use crate::input_read_context::{ReadContextSelection, live_read::LiveReadTarget};
            let expires_at = "2026-11-06T00:02:00Z";
            ReadContextSelection {
                tool_names: vec![name.into()],
                live_targets: vec![LiveReadTarget {
                    device_id: "a".into(),
                    tool_name: name.into(),
                    object_ref: ObjectRef {
                        token: "observed-live-resource".into(),
                        snapshot_id: "snapshot".into(),
                        object_kind: kind,
                        expires_at: expires_at.into(),
                    },
                    interactive_session_incarnation: "worker".into(),
                    readiness_expires_at_unix_ms: desk_utils::datetime::parse_rfc3339(expires_at)
                        .map(desk_utils::datetime::unix_millis)
                        .unwrap() as u64,
                }],
                ..ReadContextSelection::default()
            }
        });
        if original.is_some() {
            assert!(
                read_tools(&devices, &session, registry, true, None).is_empty(),
                "{name}"
            );
        }
        let reads = read_tools(&devices, &session, registry, true, original.as_ref());
        let seam = OriginalReads(original);
        let [(registered, callable)] = reads.as_slice() else {
            panic!("{name}: missing projected tool");
        };
        assert_eq!(registered.name(), name);
        let mut model_spec = registered.spec.clone();
        crate::ui_model_ids::project_tool(&mut model_spec);
        assert_eq!(
            model_spec.parameters_schema["required"]
                .as_array()
                .is_some_and(|fields| fields.contains(&json!("target_ref"))),
            !matches!(
                name,
                "inspect_desktop_ui"
                    | "read_current_screen"
                    | "inspect_live_document"
                    | "inspect_live_spreadsheet"
                    | "inspect_live_presentation"
            ),
            "{name}"
        );
        let mut fixed_spec = descriptor.tool_spec.clone();
        crate::ui_model_ids::project_tool(&mut fixed_spec);
        let mut selected_schema = model_spec.parameters_schema["properties"].clone();
        selected_schema
            .as_object_mut()
            .unwrap()
            .remove("target_ref");
        assert_eq!(
            selected_schema,
            fixed_spec
                .parameters_schema
                .get("properties")
                .cloned()
                .unwrap_or_else(|| json!({})),
            "{name}"
        );
        assert!(
            read_tools(&devices[1..], &session, registry, true, None).is_empty(),
            "{name}"
        );
        if name == "read_current_screen" {
            assert!(read_tools(&devices, &session, registry, false, None).is_empty());
        }
        let mut wrapped = args.clone();
        wrapped["target_ref"] = json!("a");
        let (selector, native) =
            selected_read(&tool(name, wrapped)).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(selector, "a");
        assert_eq!(
            serde_json::from_str::<Value>(&native.arguments_json).unwrap(),
            args
        );
        let (capability, _) = crate::read_tools::build_read_operation(&native)
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(capability, descriptor.required_capability, "{name}");
        let risk = crate::provider_preflight::classify_provider_call(descriptor, &native).unwrap();
        let target = devices[0].read_target.as_ref().unwrap();
        if risk == CapabilityRiskTier::R0 {
            assert!(*callable, "{name}");
            assert!(covered(&session, &native, target));
            continue;
        }
        assert!(
            !callable,
            "{name}: sensitive read was advertised before approval"
        );
        let denied = plan_device_permission(
            &seam,
            Some(registry),
            Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
            &session,
            &devices,
            &reads,
            &proposal(name, "b", args.clone()),
            "p",
            NOW,
        )
        .await;
        assert!(
            denied.unwrap().is_err(),
            "{name}: device B does not report readiness"
        );
        let mut approved = plan_device_permission(
            &seam,
            Some(registry),
            Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
            &session,
            &devices,
            &reads,
            &proposal(name, "a", args),
            "p",
            NOW,
        )
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(approved.selected_device_target(), Some(target), "{name}");
        assert!(!covered(&session, &native, target), "{name}");
        approved.state = PermissionRequestState::Approved;
        session.permission_requests.push(approved);
        assert!(
            require_current_read_target(&session, &native, target, 1)
                .unwrap_or_else(|e| panic!("{name}: {e:?}"))
        );
        let mut later = session.clone();
        let targets = later.agent_request_targets().unwrap().to_vec();
        later.input_revision += 1;
        later
            .begin_focus_epoch(later.input_revision, Vec::new())
            .unwrap();
        later.bind_agent_input_targets(&targets).unwrap();
        assert!(
            require_current_read_target(&later, &native, target, 1).unwrap_or_else(|error| {
                panic!("{name}: original approval lost on follow-up: {error:?}")
            })
        );
        assert!(
            !covered(&later, &native, devices[1].read_target.as_ref().unwrap()),
            "{name}: A approval authorized B"
        );
        assert!(
            !covered(
                &session,
                &native,
                &SelectedDeviceTarget {
                    connection_id: "reconnected".into(),
                    ..target.clone()
                }
            ),
            "{name}: approval survived a changed connection"
        );
        assert!(
            !covered(
                &session,
                &native,
                &SelectedDeviceTarget {
                    readiness_revision: 2,
                    ..target.clone()
                }
            ),
            "{name}: approval survived changed readiness"
        );
    }
}

/// The read is admitted on this target and covered by an approval.
fn covered(
    session: &PersistedAgentSession,
    call: &ToolCall,
    target: &SelectedDeviceTarget,
) -> bool {
    require_current_read_target(session, call, target, 1).unwrap_or(false)
}

#[test]
fn process_arguments_cannot_escalate_an_unapproved_read() {
    let target = device("a", vec![]).read_target.unwrap();
    let session = session();
    let basic = tool("read_process_list", json!({"allow_unfiltered":true}));
    assert!(covered(&session, &basic, &target));
    let sensitive = tool(
        "read_process_list",
        json!({
            "allow_unfiltered":true, "include_command_line":true
        }),
    );
    assert!(!covered(&session, &sensitive, &target));
    assert!(
        require_observed_desktop_target(
            &session,
            "a",
            "read_current_screen",
            &json!({"window_id":"w1"})
        )
        .is_err()
    );
}

#[tokio::test]
async fn desktop_object_approval_and_dispatch_keep_the_observed_device_and_incarnation() {
    use crate::chat::{ChatMessage, ChatRole};
    use crate::model_message_labels::{ReadResultLabel, read_result_envelope};
    use crate::seam::ToolOutputFormat;

    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let screen = registry.capability_for_tool("read_current_screen").unwrap();
    let ui = registry.capability_for_tool("inspect_desktop_ui").unwrap();
    let mut session = session();
    let ready = vec![
        screen.wire.capability_id.clone(),
        ui.wire.capability_id.clone(),
    ];
    let devices = [device("a", ready.clone()), device("b", ready)];
    let window = |snapshot: &str| {
        json!({"token":"same-window-token","snapshot_id":snapshot,
            "object_kind":"window","expires_at":""})
    };
    for (device, snapshot) in [("a", "snapshot-a"), ("b", "snapshot-b")] {
        let mut call = tool("inspect_desktop_ui", json!({}));
        call.id = format!("observe-{device}");
        let element = format!("native-element-{device}");
        let content = json!({"ReadContext":{"DesktopUiInspect":{
            "owner_selectable_windows":[{"title":"Identical title","object_ref":window(snapshot)}],
            "nodes":[{"element_id":element,"object_ref":{"token":element,"snapshot_id":snapshot,
                "object_kind":"ui_element","expires_at":""}}]
        }}})
        .to_string();
        let output = ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: ToolOutputFormat::Json,
            content: content.clone(),
            image_data_url: None,
            document_preview: None,
        };
        let mut observation =
            ChatMessage::text(format!("result-{device}"), ChatRole::Tool, content);
        observation.tool_call_id = Some(call.id.clone());
        observation.tool_ok = Some(true);
        observation.data_envelope = Some(
            read_result_envelope(
                registry,
                &call,
                &output,
                ReadResultLabel {
                    envelope_id: format!("envelope-{device}"),
                    observation_id: format!("observation-{device}"),
                    source_object_id: Some(format!("{device}:{}", call.id)),
                    observed_at_unix_ms: 1,
                },
            )
            .unwrap(),
        );
        let mut agent = ChatMessage::text(format!("inspect-{device}"), ChatRole::Assistant, "");
        agent.tool_calls.push(call.to_ref());
        session.conversation.extend([agent, observation]);
    }
    session
        .ui_references
        .observe(&session.conversation)
        .unwrap();
    let resolve = |call: &ToolCall, session: &PersistedAgentSession| {
        crate::ui_model_ids::resolve_session_call_with_context(call, session, 1, None).unwrap()
    };
    for (alias, target) in [("w1", "a"), ("w2", "b")] {
        let implicit = tool("read_current_screen", json!({"window_id":alias}));
        let routed = infer_single_target(&implicit, &session).unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&routed.arguments_json).unwrap()["target_ref"],
            target
        );
        let wrong = tool(
            "read_current_screen",
            json!({"window_id":alias,"target_ref":if target == "a" {"b"} else {"a"}}),
        );
        assert!(infer_single_target(&wrong, &session).is_err());
    }
    let conflict = tool(
        "request_permissions",
        json!({"items":[
            {"tool_name":"read_current_screen","exact_input":{"window_id":"w1"}},
            {"tool_name":"read_current_screen","exact_input":{"window_id":"w2"}}
        ]}),
    );
    assert!(infer_single_target(&conflict, &session).is_err());
    let unknown = tool("read_current_screen", json!({"window_id":"invented"}));
    assert!(infer_single_target(&unknown, &session).unwrap().is_none());
    let reads = read_tools(&devices, &session, registry, true, None);
    let input_a = json!({"window":window("snapshot-a")});
    let input_b = json!({"window":window("snapshot-b")});
    // The proposal a resolved direct call makes, with its exact input.
    let propose = |call: &ToolCall, session: &PersistedAgentSession| {
        let mut input: Value =
            serde_json::from_str(&resolve(call, session).arguments_json).unwrap();
        let reference = input.as_object_mut().unwrap().remove("target_ref").unwrap();
        proposal(&call.name, reference.as_str().unwrap(), input)
    };
    let window_call = |alias: &str| {
        tool(
            "read_current_screen",
            json!({"target_ref":"a","window_id":alias}),
        )
    };
    let proposal_a = propose(&window_call("w1"), &session);
    assert!(
        crate::ui_model_ids::resolve_session_call_with_context(
            &window_call("w2"),
            &session,
            1,
            None
        )
        .is_err()
    );
    let proposal_b = tool(
        REQUEST_CAPABILITY_GRANTS_TOOL_NAME,
        json!({"target_ref":"a","items":[{"tool_name":"read_current_screen","exact_input":{"window":window("snapshot-b")},"reason":"Capture"}]}),
    );
    let mut request = plan_device_permission(
        &NoDeviceCommands,
        Some(registry),
        Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
        &session,
        &devices,
        &reads,
        &proposal_a,
        "permission-a",
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        plan_device_permission(
            &NoDeviceCommands,
            Some(registry),
            Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
            &session,
            &devices,
            &reads,
            &proposal_b,
            "permission-b",
            NOW,
        )
        .await
        .unwrap()
        .is_err()
    );
    request.state = PermissionRequestState::Approved;
    session.permission_requests.push(request);
    let a = devices[0].read_target.as_ref().unwrap();
    let b = devices[1].read_target.as_ref().unwrap();
    let (reference, native) = selected_read(&resolve(
        &tool(
            "read_current_screen",
            json!({"target_ref":"a","window_id":"w1"}),
        ),
        &session,
    ))
    .unwrap();
    assert_eq!(reference, "a");
    assert_eq!(
        serde_json::from_str::<Value>(&native.arguments_json).unwrap(),
        input_a
    );
    assert!(covered(&session, &native, a));
    assert!(!covered(
        &session,
        &tool("read_current_screen", input_b.clone()),
        a
    ));
    let mut reused_token = session.conversation.last().unwrap().clone();
    reused_token
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some("a:observe-b".into());
    session.conversation.push(reused_token);
    assert!(
        require_observed_desktop_target(&session, "a", "read_current_screen", &input_b).is_ok()
    );
    assert!(
        !covered(&session, &tool("read_current_screen", input_b.clone()), a),
        "a newly observed incarnation on the same device needs a new approval"
    );
    assert!(!covered(&session, &tool("read_current_screen", input_b), b));
    for (target, element, allowed) in [("a", "e1", true), ("b", "e1", false), ("b", "e2", true)] {
        let raw = tool(
            "inspect_desktop_ui",
            json!({"target_ref":target,"element_id":element,"element_only":true}),
        );
        if !allowed {
            assert!(
                crate::ui_model_ids::resolve_session_call_with_context(&raw, &session, 1, None)
                    .is_err()
            );
            continue;
        }
        let call = propose(&raw, &session);
        let permission = plan_device_permission(
            &NoDeviceCommands,
            Some(registry),
            Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
            &session,
            &devices,
            &reads,
            &call,
            "control",
            NOW,
        )
        .await
        .unwrap();
        assert_eq!(
            permission.is_ok(),
            allowed,
            "{target}/{element}: {permission:?}"
        );
    }
}

#[tokio::test]
async fn explicit_display_must_have_been_observed_on_the_selected_device() {
    use crate::chat::{ChatMessage, ChatRole};
    use crate::model_message_labels::{ReadResultLabel, read_result_envelope};
    use crate::seam::ToolOutputFormat;

    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let desktop = registry
        .capability_for_tool("inspect_desktop_session")
        .unwrap();
    let screen = registry.capability_for_tool("read_current_screen").unwrap();
    let mut session = session();
    let devices = [
        device(
            "a",
            vec![
                desktop.wire.capability_id.clone(),
                screen.wire.capability_id.clone(),
            ],
        ),
        device("b", vec![screen.wire.capability_id.clone()]),
    ];
    let reads = read_tools(&devices, &session, registry, true, None);
    let content = json!({"ReadContext":{"DesktopSessionInspect":{"displays":[
        {"display":"opaque-one","name":"One"}, {"display":"opaque-two","name":"Two"}
    ]}}})
    .to_string();
    let output = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: ToolOutputFormat::Json,
        content: content.clone(),
        image_data_url: None,
        document_preview: None,
    };
    let mut observation = ChatMessage::text("desktop-result", ChatRole::Tool, content);
    observation.tool_call_id = Some("call".into());
    observation.data_envelope = Some(
        read_result_envelope(
            registry,
            &tool("inspect_desktop_session", json!({})),
            &output,
            ReadResultLabel {
                envelope_id: "envelope".into(),
                observation_id: "observation".into(),
                source_object_id: Some("a:call".into()),
                observed_at_unix_ms: 1,
            },
        )
        .unwrap(),
    );
    let resolved = observation.clone();
    observation.text = r#"{"result_externalized":true}"#.into();
    observation.tool_ok = Some(true);
    observation.resolved_result = Some(Box::new(resolved));
    session.conversation.push(observation);
    for (target, display, permitted) in [
        ("a", "opaque-two", true),
        ("b", "opaque-two", false),
        ("a", "invented", false),
    ] {
        let request = plan_device_permission(
            &NoDeviceCommands,
            Some(registry),
            Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
            &session,
            &devices,
            &reads,
            &proposal("read_current_screen", target, json!({"display":display})),
            "p",
            NOW,
        )
        .await
        .unwrap();
        assert_eq!(request.is_ok(), permitted, "{target}/{display}");
    }
}

#[test]
fn sole_target_uses_its_frozen_public_reference_after_reopen() {
    use crate::dynamic_run::AgentInputTarget;

    let mut session = session();
    let read = tool("read_system_info", json!({}));
    assert!(infer_single_target(&read, &session).unwrap().is_none());
    session.input_revision += 1;
    session
        .begin_focus_epoch(session.input_revision, Vec::new())
        .unwrap();
    let only = AgentInputTarget {
        reference: "public-mac".into(),
        device_id: "42".into(),
        member_generation: Some(2),
    };
    session
        .bind_agent_input_targets(std::slice::from_ref(&only))
        .unwrap();
    assert!(
        session
            .bind_agent_input_targets(&[AgentInputTarget {
                reference: "renamed".into(),
                ..only.clone()
            }])
            .is_err()
    );
    let restored =
        PersistedAgentSession::decode_json(&session.encode_json_for_storage().unwrap()).unwrap();
    assert_eq!(restored.agent_request_device("public-mac"), Some(&only));
    assert!(restored.agent_request_device("42").is_none());
    let inferred = infer_single_target(&read, &restored).unwrap().unwrap();
    assert_eq!(selected_read(&inferred).unwrap().0, "public-mac");
    let explicit = tool("read_system_info", json!({"target_ref":"unknown"}));
    assert!(infer_single_target(&explicit, &restored).unwrap().is_none());

    let ask = tool(
        REQUEST_CAPABILITY_GRANTS_TOOL_NAME,
        json!({"items":[{"tool_name":"inspect_desktop_ui","exact_input":{}}]}),
    );
    let inferred = infer_single_target(&ask, &restored).unwrap().unwrap();
    let args: Value = serde_json::from_str(&inferred.arguments_json).unwrap();
    assert_eq!(args["target_ref"], "public-mac");
    assert!(
        args["items"][0]["exact_input"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    let web = tool(
        REQUEST_CAPABILITY_GRANTS_TOOL_NAME,
        json!({"items":[{"tool_name":"fetch_public_web_page","exact_input":{"url":"https://example.com/"}}]}),
    );
    assert!(infer_single_target(&web, &restored).unwrap().is_none());
}

#[test]
fn every_native_action_uses_the_registered_schema_and_original_device_projection() {
    let session = session();
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let descriptors = registry
        .providers()
        .flat_map(|provider| &provider.capabilities)
        .filter(|descriptor| selected_action_descriptor(descriptor))
        .collect::<Vec<_>>();
    let ids = descriptors
        .iter()
        .map(|descriptor| descriptor.wire.capability_id.clone())
        .collect();
    let mut device = device("a", ids);
    device.approved_read_tools = descriptors
        .iter()
        .map(|descriptor| descriptor.wire.tool_name.clone())
        .collect();
    let projected = read_tools(&[device], &session, registry, true, None);
    for descriptor in descriptors {
        let (tool, callable) = projected
            .iter()
            .find(|(tool, _)| tool.name() == descriptor.wire.tool_name)
            .unwrap_or_else(|| panic!("missing native action {}", descriptor.wire.tool_name));
        assert!(*callable);
        let mut schema = tool.spec.parameters_schema.clone();
        schema["properties"]
            .as_object_mut()
            .unwrap()
            .remove("target_ref");
        if let Some(required) = schema["required"].as_array_mut() {
            required.retain(|field| field != "target_ref");
        }
        let mut native_schema = descriptor.tool_spec.parameters_schema.clone();
        if native_schema.get("required").is_none() && schema.get("required").is_some() {
            native_schema["required"] = json!([]);
        }
        assert_eq!(schema, native_schema, "{}", tool.name());
    }
}

#[tokio::test]
async fn browser_open_permission_is_exact_and_bound_to_the_original_device() {
    let mut session = session();
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let name = "browser_open_page";
    let descriptor = registry.capability_for_tool(name).unwrap();
    assert!(selected_action_descriptor(descriptor));
    let mut devices = [
        device("a", vec![descriptor.wire.capability_id.clone()]),
        device("b", vec![]),
    ];
    devices[0].ready_capabilities = vec![Capability::BrowserPageObserve];
    let reads = read_tools(&devices, &session, registry, true, None);
    let [(registered, callable)] = reads.as_slice() else {
        panic!("expected the browser operation")
    };
    assert_eq!(registered.name(), name);
    assert!(!callable);
    let exact = json!({"target":{"url":"https://example.com/","origin":{"kind":"https","host_ascii":"example.com","port":443}}});
    let propose = |target| proposal(name, target, exact.clone());
    let plan = plan_device_permission(
        &NoDeviceCommands,
        Some(registry),
        Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
        &session,
        &devices,
        &reads,
        &propose("a"),
        "browser-permission",
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(plan.selected_device_id(), Some("a"));
    assert_eq!(
        plan.items[0].canonical_input_json.as_deref(),
        Some(
            canonical_selected_read_input(name, exact.clone())
                .unwrap()
                .as_str()
        )
    );
    assert!(
        plan_device_permission(
            &NoDeviceCommands,
            Some(registry),
            Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
            &session,
            &devices,
            &reads,
            &propose("b"),
            "wrong-device",
            NOW
        )
        .await
        .unwrap()
        .is_err()
    );
    session.permission_requests.push(plan);
    let native = selected_action_device(
        &session,
        &tool(name, json!({"target_ref":"a","target":exact["target"]})),
    )
    .unwrap();
    assert_eq!(native.as_deref(), Some("a"));
    assert!(
        selected_action_device(
            &session,
            &tool(
                name,
                json!({"target_ref":"elsewhere","target":exact["target"]})
            )
        )
        .is_err()
    );
    session.agent_role = crate::subagent::AgentRole::Coordinator {
        workbench_id: "workbench".into(),
        request_id: None,
        issue_source: None,
    };
    assert!(read_tools(&devices, &session, registry, true, None).is_empty());
    assert!(
        selected_action_device(
            &session,
            &tool(name, json!({"target_ref":"a","target":exact["target"]}))
        )
        .is_err()
    );
}

#[tokio::test]
async fn selected_ui_scope_bundles_observation_and_keeps_each_grant_on_the_same_device() {
    use crate::chat::{ChatMessage, ChatRole};
    use crate::dynamic_run::{PermissionDecisionItem, PermissionItemDecision};
    use crate::model_message_labels::{ReadResultLabel, read_result_envelope};
    use crate::permission_grant::{PermissionGrantIssuanceContext, build_permission_grants};
    use crate::seam::ToolOutputFormat;
    use desk_agent_protocol::capability_provider::ProductSurface;
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let mut session = session();
    let app = json!({"token":"observed-app","snapshot_id":"apps","object_kind":"application","expires_at":"2026-11-06T00:10:00Z"});
    let text = json!({"ReadContext":{"DesktopSessionInspect":{
        "session":{"token":"session","snapshot_id":"apps","object_kind":"desktop_session","expires_at":"2026-11-06T00:10:00Z"},
        "os":"macos","interactive_session_incarnation":"worker","active_application":app,"active_application_name":"Calendar"
    }}}).to_string();
    let call = tool("inspect_desktop_session", json!({}));
    let output = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: ToolOutputFormat::Json,
        content: text.clone(),
        image_data_url: None,
        document_preview: None,
    };
    let mut message = ChatMessage::text("observed", ChatRole::Tool, text);
    message.tool_call_id = Some(call.id.clone());
    message.tool_ok = Some(true);
    message.data_envelope = Some(
        read_result_envelope(
            registry,
            &call,
            &output,
            ReadResultLabel {
                envelope_id: "observed-device-a".into(),
                observation_id: "desktop-a".into(),
                source_object_id: Some(format!("a:{}", call.id)),
                observed_at_unix_ms: 1,
            },
        )
        .unwrap(),
    );
    session.conversation.extend([
        ChatMessage::agent_tool_calls("observation", "", vec![call.to_ref()]),
        message,
    ]);
    let names = [
        "execute_ui_actions",
        "inspect_desktop_session",
        "inspect_desktop_ui",
    ];
    let capabilities = names
        .iter()
        .map(|name| registry.capability_for_tool(name).unwrap())
        .collect::<Vec<_>>();
    let mut devices = [
        device(
            "a",
            capabilities
                .iter()
                .map(|c| c.wire.capability_id.clone())
                .collect(),
        ),
        device(
            "b",
            capabilities
                .iter()
                .map(|c| c.wire.capability_id.clone())
                .collect(),
        ),
    ];
    for device in &mut devices {
        device.ready_capabilities = capabilities.iter().map(|c| c.required_capability).collect();
    }
    let reads = read_tools(&devices, &session, registry, true, None);
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let proposal = tool(
            REQUEST_CAPABILITY_GRANTS_TOOL_NAME,
            json!({"target_ref":"a","items":[{
                "item_id":"ui", "tool_name":"execute_ui_actions", "reason":"Use the observed Calendar app",
                "application_scope":{"application":app,"actions":["invoke"]}
            }]}),
        );
        let mut request = plan_device_permission(
            &NoDeviceCommands,
            Some(registry),
            Some(surface),
            &session,
            &devices,
            &reads,
            &proposal,
            "ui-permission",
            NOW,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(request.items.len(), 3);
        assert_eq!(request.selected_device_id(), Some("a"));
        let now = desk_utils::datetime::parse_rfc3339(NOW)
            .map(desk_utils::datetime::unix_millis)
            .unwrap() as u64;
        let inventory = capabilities
            .iter()
            .map(
                |capability| crate::capability_availability::CapabilityAvailability {
                    provider_id: registry
                        .provider_for_capability(&capability.wire.capability_id)
                        .unwrap()
                        .wire
                        .provider_id
                        .clone(),
                    capability_id: capability.wire.capability_id.clone(),
                    tool_name: capability.wire.tool_name.clone(),
                    compiled: true,
                    enabled: true,
                    connected: true,
                    ready: true,
                    reason: None,
                },
            )
            .collect::<Vec<_>>();
        let decisions = request
            .items
            .iter()
            .map(|item| PermissionDecisionItem {
                item_id: item.item_id.clone(),
                decision: PermissionItemDecision::Approve {
                    resource_scope: item.resource_scope.clone(),
                    operation_scope: item.operation_scope.clone(),
                    export_destinations: vec![],
                    max_uses: 1,
                },
            })
            .collect::<Vec<_>>();
        let grants = build_permission_grants(
            &session,
            &request,
            &decisions,
            &PermissionGrantIssuanceContext {
                surface,
                registry,
                inventory: &inventory,
                readiness_revision: 1,
                now_unix_ms: now,
                implicit_fresh_object_refs: &[],
            },
            None,
        )
        .unwrap();
        assert_eq!(grants.len(), 3);
        assert!(grants.iter().all(|grant| grant.target_device_id == "a"));
        request.state = PermissionRequestState::Approved;
        let mut restored = session.clone();
        restored.permission_requests.push(request.clone());
        let exposed = approved_read_tools(
            &restored,
            devices[0].read_target.as_ref().unwrap(),
            &grants,
            now,
        );
        assert!(
            names
                .iter()
                .all(|name| exposed.iter().any(|tool| tool == name))
        );
        request.items[1].selected_device_target = devices[1].read_target.clone();
        assert!(request.validate().is_err());
        let mut wrong: Value = serde_json::from_str(&proposal.arguments_json).unwrap();
        wrong["target_ref"] = json!("b");
        let wrong = ToolCall {
            arguments_json: wrong.to_string(),
            ..proposal
        };
        assert!(
            plan_device_permission(
                &NoDeviceCommands,
                Some(registry),
                Some(surface),
                &session,
                &devices,
                &reads,
                &wrong,
                "wrong-device",
                NOW
            )
            .await
            .unwrap()
            .is_err()
        );
    }
}

#[test]
fn fixed_and_selectable_single_device_share_the_projected_tool_contract() {
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let mut selectable = session();
    selectable.input_revision += 1;
    selectable
        .begin_focus_epoch(selectable.input_revision, Vec::new())
        .unwrap();
    selectable
        .bind_agent_request_targets(vec!["a".into()])
        .unwrap();
    let mut fixed = selectable.clone();
    fixed.device_id = "a".into();
    assert!(fixed.has_admitted_agent_input());
    assert!(!fixed.has_admitted_personal_input());
    let capabilities = registry
        .providers()
        .flat_map(|provider| &provider.capabilities)
        .map(|descriptor| descriptor.wire.capability_id.clone())
        .collect();
    let devices = [device("a", capabilities)];
    let selected_tools = read_tools(&devices, &selectable, registry, true, None);
    let fixed_tools = read_tools(&devices, &fixed, registry, true, None);
    assert!(!selected_tools.is_empty());
    assert_eq!(selected_tools.len(), fixed_tools.len());
    for ((selected, selected_callable), (fixed_tool, fixed_callable)) in
        selected_tools.iter().zip(&fixed_tools)
    {
        assert_eq!(selected.spec, fixed_tool.spec, "{}", selected.name());
        assert_eq!(selected.effect, fixed_tool.effect);
        assert_eq!(selected_callable, fixed_callable);
    }
    let call = tool("read_system_info", json!({}));
    let fixed_call = infer_single_target(&call, &fixed).unwrap().unwrap();
    let selected_call = infer_single_target(&call, &selectable).unwrap().unwrap();
    assert_eq!(fixed_call, selected_call);
    assert_eq!(selected_read(&fixed_call).unwrap().0, "a");
    fixed
        .resolve_agent_action_device(Some("b"), None)
        .unwrap_err();
    let restored =
        PersistedAgentSession::decode_json(&fixed.encode_json_for_storage().unwrap()).unwrap();
    assert_eq!(
        restored.agent_request_targets(),
        fixed.agent_request_targets()
    );
}

#[test]
fn approved_command_visibility_uses_live_device_authority_across_continuations() {
    use crate::dynamic_run::{PermissionDecisionItem, PermissionItemDecision};
    use crate::permission_grant::{PermissionGrantIssuanceContext, build_permission_grants};
    use desk_agent_protocol::capability_provider::ProductSurface;
    let mut session = session();
    let mut policy = crate::command_confirmation::test_policy();
    policy.actor_id = session.actor_id.clone();
    policy.target_device_id = "a".into();
    policy.directory_grants =
        crate::file_scope::TrustedDirectoryGrants::from_session(&session, "a", 1);
    policy.target_session_id = "connection-a:session-1".into();
    let registry = crate::ai_agent::ai_agent_provider_registry().with_command_policy(policy);
    let descriptor = registry.capability_for_tool("exec_command").unwrap();
    let request = build_permission_request(
        &tool(
            REQUEST_CAPABILITY_GRANTS_TOOL_NAME,
            json!({"items":[{
                "item_id":"command", "tool_name":"exec_command", "reason":"Check the owner task",
                "exact_input":{"shell":"bash","command":"echo fixture","timeout_ms":1000}
            }]}),
        ),
        &registry,
        "command-approval".into(),
        session.input_revision,
        NOW.into(),
    )
    .unwrap();
    let decisions = [PermissionDecisionItem {
        item_id: "command".into(),
        decision: PermissionItemDecision::Approve {
            resource_scope: request.items[0].resource_scope.clone(),
            operation_scope: request.items[0].operation_scope.clone(),
            export_destinations: vec![],
            max_uses: 1,
        },
    }];
    let inventory = [crate::capability_availability::CapabilityAvailability {
        provider_id: registry
            .provider_for_capability(&descriptor.wire.capability_id)
            .unwrap()
            .wire
            .provider_id
            .clone(),
        capability_id: descriptor.wire.capability_id.clone(),
        tool_name: "exec_command".into(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    let now = desk_utils::datetime::parse_rfc3339(NOW)
        .map(desk_utils::datetime::unix_millis)
        .unwrap() as u64;
    let grants = build_permission_grants(
        &session,
        &request,
        &decisions,
        &PermissionGrantIssuanceContext {
            surface: ProductSurface::OssPersonalOwner,
            registry: &registry,
            inventory: &inventory,
            readiness_revision: 1,
            now_unix_ms: now,
            implicit_fresh_object_refs: &[],
        },
        None,
    )
    .unwrap();
    let mut approved = request;
    approved.state = PermissionRequestState::Approved;
    session.permission_requests.push(approved);
    let mut device = device("a", vec![descriptor.wire.capability_id.clone()]);
    device
        .ready_capabilities
        .push(Capability::ShellExecConfirmed);
    for origin in [
        TriggerOrigin::PermissionDecision,
        TriggerOrigin::GoalContinuation,
        TriggerOrigin::ScheduledContinuation,
    ] {
        session.trigger_origin = origin;
        device.approved_read_tools =
            approved_read_tools(&session, device.read_target.as_ref().unwrap(), &grants, now);
        assert_eq!(device.approved_read_tools, ["exec_command"], "{origin:?}");
        assert!(
            command_tool(&session, std::slice::from_ref(&device), &registry)
                .is_some_and(|(_, approved)| approved),
            "{origin:?}"
        );
        let mut spent = grants.clone();
        spent[0].remaining_uses = 0;
        device.approved_read_tools =
            approved_read_tools(&session, device.read_target.as_ref().unwrap(), &spent, now);
        // A spent approval no longer pins the command; the tool may still be
        // offered for a new call-time proposal.
        assert!(
            !command_tool(&session, std::slice::from_ref(&device), &registry)
                .is_some_and(|(_, approved)| approved)
        );
    }
}

#[test]
fn native_canonical_input_excludes_the_model_device_selector() {
    let native = r#"{"overview":true}"#;
    let selected = r#"{"target_ref":"mac","overview":true}"#;
    let expected = native_canonical_input("inspect_desktop_ui", native).unwrap();
    assert_eq!(
        native_canonical_input("inspect_desktop_ui", selected).as_deref(),
        Some(expected.as_str())
    );
    assert!(!expected.contains("target_ref"));
    assert!(native_canonical_input("inspect_desktop_ui", "[]").is_none());
}

#[test]
fn a_copied_device_selector_on_a_native_ui_action_must_match_the_observed_application() {
    use crate::chat::{ChatMessage, ChatRole};
    use crate::model_message_labels::{ReadResultLabel, read_result_envelope};
    use crate::seam::ToolOutputFormat;
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let mut session = session();
    let app = json!({"token":"observed-app","snapshot_id":"apps","object_kind":"application","expires_at":"2026-11-06T00:10:00Z"});
    let text = json!({"ReadContext":{"DesktopSessionInspect":{
        "session":{"token":"session","snapshot_id":"apps","object_kind":"desktop_session","expires_at":"2026-11-06T00:10:00Z"},
        "os":"macos","interactive_session_incarnation":"worker","active_application":app,"active_application_name":"Calendar"
    }}}).to_string();
    let observe = tool("inspect_desktop_session", json!({}));
    let mut message = ChatMessage::text("observed", ChatRole::Tool, text.clone());
    message.tool_call_id = Some(observe.id.clone());
    message.tool_ok = Some(true);
    message.data_envelope = Some(
        read_result_envelope(
            registry,
            &observe,
            &ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: ToolOutputFormat::Json,
                content: text,
                image_data_url: None,
                document_preview: None,
            },
            ReadResultLabel {
                envelope_id: "observed-device-a".into(),
                observation_id: "desktop-a".into(),
                source_object_id: Some(format!("a:{}", observe.id)),
                observed_at_unix_ms: 1,
            },
        )
        .unwrap(),
    );
    session.conversation.extend([
        ChatMessage::agent_tool_calls("observation", "", vec![observe.to_ref()]),
        message,
    ]);
    let input = json!({"application":app,"steps":[{"action":{"kind":"invoke"},"element_id":"e1"}]});
    let mut call = tool("execute_ui_actions", input);
    for target in ["a", "b", "z"] {
        let mut value: Value = serde_json::from_str(&call.arguments_json).unwrap();
        value["target_ref"] = json!(target);
        call.arguments_json = value.to_string();
        if target == "a" {
            assert_eq!(
                selected_action_device(&session, &call).unwrap().as_deref(),
                Some("a")
            );
        } else {
            assert!(selected_action_device(&session, &call).is_err());
        }
    }
}

#[test]
fn each_request_device_reports_its_command_sandbox_and_identity() {
    use desk_agent_protocol::computer_use::{COMPUTER_USE_SCHEMA_VERSION, ComputerUseReadiness};
    use desk_agent_protocol::exec::{
        ExecIdentity, ExecSandboxSupport, ExecSandboxUnsupportedReason,
    };
    let readiness = |exec_sandbox, exec_identity| ComputerUseReadiness {
        schema_version: COMPUTER_USE_SCHEMA_VERSION,
        revision: 1,
        observed_at: "2026-08-31T00:00:00Z".into(),
        expires_at: "2026-08-31T00:01:00Z".into(),
        server_api_version: 1,
        os: "linux".into(),
        interactive_user_home: None,
        interactive_session_incarnation: "worker-1".into(),
        local_ceiling_revision: 1,
        unattended_command_execution: false,
        exec_sandbox,
        exec_identity,
        capabilities: vec![],
        context_references: vec![],
    };
    let standard = ExecIdentity {
        elevated: false,
        system: false,
        root: false,
    };
    let mut supported = device("a", vec![]);
    supported.native_readiness = Some(readiness(ExecSandboxSupport::Supported, standard));
    let mut root = device("b", vec![]);
    // A root worker cannot be sandboxed even when the probe reports support.
    root.native_readiness = Some(readiness(
        ExecSandboxSupport::Supported,
        ExecIdentity {
            root: true,
            ..standard
        },
    ));
    let mut old_kernel = device("c", vec![]);
    old_kernel.native_readiness = Some(readiness(
        ExecSandboxSupport::Unsupported(ExecSandboxUnsupportedReason::KernelUnsupported),
        standard,
    ));
    let missing = device("missing-report", vec![]);
    let mut offline = device("offline", vec![]);
    offline.online = false;
    let devices = [supported, root, old_kernel, missing, offline];
    let prompt = catalogue(
        &session(),
        &devices,
        &[],
        None,
        true,
        &std::collections::BTreeSet::new(),
    );
    let text = prompt.text();
    assert!(text.contains("command_sandbox reports whether exec_command"));
    let json = text
        .split_once("{\"request_devices\":")
        .map(|(_, rest)| format!("{{\"request_devices\":{rest}"))
        .unwrap();
    let catalogue: Value = serde_json::Deserializer::from_str(&json)
        .into_iter::<Value>()
        .next()
        .unwrap()
        .unwrap();
    let entries = catalogue["request_devices"].as_array().unwrap();
    assert!(entries[0].get("capability_report").is_none());
    assert_eq!(entries[3]["capability_report"], "none_current");
    assert!(entries[4].get("capability_report").is_none());
    assert_eq!(entries[0]["command_sandbox"], "supported");
    assert_eq!(entries[0]["command_identity"], "standard_user");
    assert_eq!(
        entries[1]["command_sandbox"],
        serde_json::json!({"unsupported":"system_identity"})
    );
    assert_eq!(entries[1]["command_identity"], "root");
    assert_eq!(
        entries[2]["command_sandbox"],
        serde_json::json!({"unsupported":"kernel_unsupported"})
    );
    // Without command permissions nothing about commands is projected.
    let text = catalogue_text(&devices);
    assert!(!text.contains("command_sandbox"));
}

fn catalogue_text(devices: &[RequestDevice]) -> String {
    catalogue(
        &session(),
        devices,
        &[],
        None,
        false,
        &std::collections::BTreeSet::new(),
    )
    .text()
    .to_owned()
}

/// A selected-device text read is approved and executed under the same input:
/// the grant binds the file source, so any window of that file reuses it.
#[test]
fn selected_text_read_binds_the_source_like_the_runtime_grant_check() {
    let name = crate::tool_names::READ_TEXT_FILE;
    let source = json!({"file_result_call_id":"call-1","entry_name":"b.txt"});
    let windowed =
        json!({"file_result_call_id":"call-1","entry_name":"b.txt","start_line":5,"max_lines":10});
    let approved = canonical_selected_read_input(name, source.clone()).unwrap();
    assert_eq!(
        approved,
        crate::permission_tools::canonical_tool_permission_input_json(name, source).unwrap()
    );
    assert_eq!(
        canonical_selected_read_input(name, windowed.clone()).unwrap(),
        approved
    );
    assert_eq!(
        crate::permission_tools::canonical_tool_permission_input_json(name, windowed).unwrap(),
        approved
    );
}

#[test]
fn approved_command_of_an_unsettled_group_does_not_authorize() {
    use crate::command_confirmation::CommandConfirmation;
    let mut session = session();
    let mut policy = crate::command_confirmation::test_policy();
    policy.actor_id = session.actor_id.clone();
    policy.target_device_id = "a".into();
    policy.directory_grants =
        crate::file_scope::TrustedDirectoryGrants::from_session(&session, "a", 1);
    policy.target_session_id = "connection-a:session-1".into();
    let registry = crate::ai_agent::ai_agent_provider_registry().with_command_policy(policy);
    let mut approved = build_permission_request(
        &tool(
            REQUEST_CAPABILITY_GRANTS_TOOL_NAME,
            json!({"items":[{
                "item_id":"command", "tool_name":"exec_command", "reason":"Check the owner task",
                "exact_input":{"shell":"bash","command":"echo fixture","timeout_ms":1000}
            }]}),
        ),
        &registry,
        "command-approval".into(),
        session.input_revision,
        NOW.into(),
    )
    .unwrap();
    approved.state = PermissionRequestState::Approved;
    let canonical = approved.items[0].canonical_input_json.clone().unwrap();
    session.permission_requests.push(approved.clone());
    assert!(CommandConfirmation::approved_request_for_call(&session, "a", &canonical).is_ok());
    // The same approval inside a group whose other request is still pending
    // authorizes nothing yet.
    let group = |order| {
        Some(crate::dynamic_run::PermissionRequestGroup {
            group_id: "group".into(),
            order,
            size: 2,
        })
    };
    session.permission_requests[0].group = group(0);
    session
        .permission_requests
        .push(crate::dynamic_run::PermissionRequest {
            request_id: "member".into(),
            state: PermissionRequestState::Pending,
            group: group(1),
            ..approved
        });
    assert!(CommandConfirmation::approved_request_for_call(&session, "a", &canonical).is_err());
    // A group that ended without deciding every request issues nothing:
    // here the owner stopped, which withdrew the other request.
    session.permission_requests[1].state = PermissionRequestState::Withdrawn;
    assert!(CommandConfirmation::approved_request_for_call(&session, "a", &canonical).is_err());
    assert_eq!(
        crate::permission_grant::group_issuance(&session, "member"),
        crate::permission_grant::GroupIssuance::Deferred
    );
    // The approved request without a grant is asked for again.
    session
        .permission_decisions
        .push(crate::dynamic_run::PermissionDecisionProjection {
            request_id: "command-approval".into(),
            input_revision: session.input_revision,
            actor: crate::dynamic_run::PermissionDecisionActor::Owner,
            items: vec![crate::dynamic_run::PermissionItemDisposition {
                review_limited: false,
                denial: None,
                item_id: "command".into(),
                approved: true,
                actor: crate::dynamic_run::PermissionDecisionActor::Owner,
                reason_code: None,
            }],
        });
    assert!(crate::permission_grant::permission_request_can_renew(
        &session,
        &session.permission_requests[0],
        &[],
        0
    ));
    // Once the whole group is decided, the approval takes effect.
    session.permission_requests[1].state = PermissionRequestState::Denied;
    assert!(CommandConfirmation::approved_request_for_call(&session, "a", &canonical).is_ok());
}

async fn plan_command(
    session: &PersistedAgentSession,
    devices: &[RequestDevice],
    io_mode: &str,
) -> Result<PermissionRequest, AgentError> {
    let mut policy = crate::command_confirmation::test_policy();
    policy.actor_id = session.actor_id.clone();
    policy.target_device_id = "a".into();
    policy.directory_grants =
        crate::file_scope::TrustedDirectoryGrants::from_session(session, "a", 1);
    policy.target_session_id = "connection-a:session-1".into();
    plan_device_permission_with(
        &NoDeviceCommands,
        Some(crate::ai_agent::ai_agent_provider_registry_ref()),
        Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
        session,
        devices,
        &[],
        &proposal(
            "exec_command",
            "a",
            json!({"shell":"bash","command":"tty","timeout_ms":1000,"io_mode":io_mode}),
        ),
        "command-permission",
        NOW,
        Some(&policy),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn interactive_commands_are_requested_only_while_the_owner_is_at_hand() {
    use crate::session::TriggerOrigin;
    let mut devices = [device("a", vec![]), device("b", vec![])];
    devices[0].ready_capabilities = vec![Capability::ShellExecConfirmed];
    for origin in [
        TriggerOrigin::User,
        TriggerOrigin::PermissionDecision,
        TriggerOrigin::ProposalDecision,
        TriggerOrigin::IssueSubscription,
        TriggerOrigin::ScheduledContinuation,
        TriggerOrigin::GoalContinuation,
        TriggerOrigin::SubAgentCompletion,
        TriggerOrigin::WorkContinuation,
    ] {
        let mut session = session();
        session.trigger_origin = origin;
        // The same command without a terminal reaches the origin check.
        let plain = plan_command(&session, &devices, "non_interactive")
            .await
            .unwrap();
        assert!(
            !plain.exact_command().unwrap().is_interactive(),
            "{origin:?}"
        );
        let interactive = plan_command(&session, &devices, "pty").await;
        // The owner's own input, or their decision resuming it.
        if matches!(
            origin,
            TriggerOrigin::User
                | TriggerOrigin::PermissionDecision
                | TriggerOrigin::ProposalDecision
        ) {
            let request = interactive.unwrap();
            assert!(
                request.exact_command().unwrap().is_interactive(),
                "{origin:?}"
            );
        } else {
            assert_eq!(
                interactive.unwrap_err().message,
                "Interactive commands require the owner's live terminal",
                "{origin:?}"
            );
        }
    }
}

#[tokio::test]
async fn selected_device_restore_changes_loads_command_policy_for_cwd_roots() {
    use desk_agent_protocol::computer_use::ObjectKind;
    use desk_agent_protocol::exec::{
        ExecFileChange, ExecFileChangeKind, ExecFileChangeRoot, ExecSnapshotRoot,
    };

    struct DeviceCommandPolicy(crate::command_confirmation::CommandPolicyContext);

    #[async_trait::async_trait(?Send)]
    impl ToolSeam for DeviceCommandPolicy {
        async fn run_read(&self, _: &ToolCall) -> Result<ToolRunOutput, AgentError> {
            unreachable!("planning a permission cannot run a tool")
        }

        async fn selected_command_policy(
            &self,
            _session: &PersistedAgentSession,
            target_ref: &str,
        ) -> Result<crate::command_confirmation::CommandPolicyContext, AgentError> {
            if target_ref == "a" {
                Ok(self.0.clone())
            } else {
                Err(AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                    message: "commands disabled".into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                })
            }
        }
    }

    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let restore_cap = registry
        .capability_for_tool(crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL)
        .unwrap();
    let mut devices = [
        device("a", vec![restore_cap.wire.capability_id.clone()]),
        device("b", vec![]),
    ];
    devices[0].ready_capabilities = vec![
        restore_cap.required_capability,
        Capability::ShellExecConfirmed,
    ];
    let mut session = session();
    let cwd_dir = desk_agent_protocol::computer_use::ObjectRef {
        token: "cwd-root".into(),
        snapshot_id: "snap".into(),
        object_kind: ObjectKind::Directory,
        expires_at: "2099-01-01T00:00:00Z".into(),
    };
    let binding = json!({
           "device_id": "a",
           "recovery_id": "e".repeat(64),
           "source_message_id": "source-receipt",
           "source_call_id": "snapshot",
           "source_envelope_id": "original-envelope",
           "roots": [ExecFileChangeRoot {
               root: ExecSnapshotRoot::Cwd { path: "/tmp/work".into() },
               directory: cwd_dir,
           }],
           "entries": [ExecFileChange {
    recreation: None,
               root: 0,
               path: "notes.txt".into(),
               kind: ExecFileChangeKind::Modified,
               before_sha256: Some("a".repeat(64)),
               after_sha256: Some("b".repeat(64)),
               size_bytes: 2,
               protected: true,
           }],
           "truncated": false,
           "outcome_unknown": false,
           "observed_restore_calls": [],
           "conflicts": {},
           "cwd_aliases": {"d7": 0}
       });
    session
        .ui_references
        .files
        .changes
        .insert("c1".into(), serde_json::from_value(binding).unwrap());
    let mut args = json!({"change":"c1"});
    crate::provider_preflight::text_file::freeze_restore_input(
        &session,
        "a",
        &mut args,
        1_700_000_000_000,
    )
    .unwrap();
    let reads = read_tools(&devices, &session, registry, true, None);
    let mut policy = crate::command_confirmation::test_policy();
    policy.actor_id = session.actor_id.clone();
    policy.target_device_id = "a".into();
    policy.commands_enabled = true;
    let seam = DeviceCommandPolicy(policy);
    let request = plan_device_permission(
        &seam,
        Some(registry),
        Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
        &session,
        &devices,
        &reads,
        &proposal(
            crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL,
            "a",
            args,
        ),
        "restore-permission",
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(request.items.len(), 1);
    assert_eq!(
        request.items[0].tool_name,
        crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL
    );
}

#[test]
fn b4_request_devices_dedups_only_directories_actually_shown_by_scope_prompt() {
    let mut s = session();
    s.device_id = "a".into();
    let long = "x".repeat(900);
    for i in 0..12 {
        let req_id = format!("req-{i}");
        let path = format!("/work/{long}/{i}");
        let dir_ref = desk_agent_protocol::computer_use::ObjectRef {
            token: format!("tok-{i}"),
            snapshot_id: "snap".into(),
            object_kind: desk_agent_protocol::computer_use::ObjectKind::Directory,
            expires_at: "2099-01-01T00:00:00Z".into(),
        };
        let subject = s
            .file_scope_subject(&s.actor_id, "a", &s.conversation_id)
            .unwrap();
        let rev = s.file_scope.revision();
        s.file_scope
            .propose(
                &subject,
                rev,
                crate::file_scope::DirectoryProposal {
                    source_directory_handle: None,
                    request_id: req_id.clone(),
                    requested_path: path.clone(),
                    canonical_path: path,
                    directory: dir_ref,
                    purpose: "Test directory".into(),
                    source: crate::file_scope::DirectoryConsentSource::ModelProposal,
                },
                1,
            )
            .unwrap();
        s.file_scope
            .decide(&subject, rev + 1, &req_id, true, 1)
            .unwrap();
    }
    s.ui_references
        .observe_file_directories(&s.file_scope)
        .unwrap();

    let (scope, shown) = crate::directory_tools::scope_prompt_with_shown(&s, 1);
    assert!(!shown.is_empty());
    assert!(
        shown.len() < 12,
        "scope_prompt should truncate at 8192 bytes"
    );
    let devices = [device("a", vec![])];
    let cat = catalogue(&s, &devices, &[], None, false, &shown);
    let scope_text = scope.text();
    let cat_text = cat.text();
    for i in 0..12 {
        let req_id = format!("req-{i}");
        let marker = format!("/work/{long}/{i}\"");
        let in_scope = scope_text.contains(&marker);
        let in_cat = cat_text.contains(&marker);
        assert_eq!(in_scope, shown.contains(&("a".into(), req_id)));
        assert_ne!(
            in_scope, in_cat,
            "directory {i} should appear in exactly one of scope_prompt or REQUEST DEVICES"
        );
    }

    // When session.device_id is empty, scope_prompt emits nothing and REQUEST DEVICES lists directories.
    s.device_id.clear();
    let (empty_scope, empty_shown) = crate::directory_tools::scope_prompt_with_shown(&s, 1);
    assert!(empty_scope.text().is_empty());
    assert!(empty_shown.is_empty());
    let cat_all = catalogue(&s, &devices, &[], None, false, &empty_shown);
    assert!(cat_all.text().contains(&format!("/work/{long}/0\"")));
}

#[test]
fn c2_projected_exec_command_and_platform_specific_sandbox_notes() {
    use desk_agent_protocol::computer_use::{COMPUTER_USE_SCHEMA_VERSION, ComputerUseReadiness};
    use desk_agent_protocol::exec::{
        ExecIdentity, ExecSandboxSupport, ExecSandboxUnsupportedReason,
    };
    let s = session();
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let standard = ExecIdentity {
        elevated: false,
        system: false,
        root: false,
    };
    let readiness = |os: &str, exec_sandbox| ComputerUseReadiness {
        schema_version: COMPUTER_USE_SCHEMA_VERSION,
        revision: 1,
        observed_at: NOW.into(),
        expires_at: "2026-11-06T00:01:00Z".into(),
        server_api_version: 1,
        os: os.into(),
        interactive_user_home: None,
        interactive_session_incarnation: "worker-1".into(),
        local_ceiling_revision: 1,
        unattended_command_execution: false,
        exec_sandbox,
        exec_identity: standard,
        capabilities: vec![],
        context_references: vec![],
    };

    let mut mac = device("a", vec![]);
    mac.ready_capabilities = vec![Capability::ShellExecConfirmed];
    mac.platform = Some("macOS");
    mac.native_readiness = Some(readiness("macos", ExecSandboxSupport::Supported));

    let mut win = device("b", vec![]);
    win.ready_capabilities = vec![Capability::ShellExecConfirmed];
    win.platform = Some("Windows");
    win.native_readiness = Some(readiness("windows", ExecSandboxSupport::Supported));

    let mut unsupported_linux = device("c", vec![]);
    unsupported_linux.ready_capabilities = vec![Capability::ShellExecConfirmed];
    unsupported_linux.platform = Some("Linux");
    unsupported_linux.native_readiness = Some(readiness(
        "linux",
        ExecSandboxSupport::Unsupported(ExecSandboxUnsupportedReason::KernelUnsupported),
    ));

    let (mut cmd_tool, _) = command_tool(&s, &[mac], registry).expect("command_tool offered");
    crate::ui_model_ids::project_tool(&mut cmd_tool.spec);
    let desc = &cmd_tool.spec.description;
    assert!(
        desc.len() < 2200,
        "projected description should stay slim: {}",
        desc.len()
    );
    assert!(!desc.contains("command template"));
    assert!(!desc.contains("approval"));
    assert!(desc.contains("it is not a security boundary"));
    assert!(!desc.contains("describe_tools"));

    let empty = std::collections::BTreeSet::new();
    let mut mac_again = device("a", vec![]);
    mac_again.platform = Some("macOS");
    mac_again.native_readiness = Some(readiness("macos", ExecSandboxSupport::Supported));
    let mac_cat = catalogue(&s, &[mac_again], &[], None, true, &empty);
    assert!(
        mac_cat
            .text()
            .contains("Choose a bounded, non-modifying command")
    );
    assert!(mac_cat.text().contains("user temporary directory"));
    assert!(!mac_cat.text().contains("named-pipe services"));
    assert!(!mac_cat.text().contains("/dev/shm"));

    let win_cat = catalogue(&s, &[win], &[], None, true, &empty);
    assert!(win_cat.text().contains("named-pipe services"));
    assert!(win_cat.text().contains("AppData\\LocalLow"));
    assert!(!win_cat.text().contains("/dev/shm"));

    let unsup_cat = catalogue(&s, &[unsupported_linux], &[], None, true, &empty);
    assert!(!unsup_cat.text().contains("/dev/shm"));
    assert!(!unsup_cat.text().contains("npm_config_cache"));
}

#[test]
fn prerequisite_hints_fit_individual_devices_in_order_without_truncating_lines() {
    let mut session = session();
    let mut devices = [device("a", vec![]), device("b", vec![])];
    devices[0].read_target = None;
    devices[1].online = false;
    session
        .ui_references
        .observe_request_devices(&devices, None)
        .unwrap();
    let hints = |slice: &[RequestDevice], remaining| {
        prerequisite_hints(
            slice,
            &session,
            crate::ai_agent::ai_agent_provider_registry_ref(),
            true,
            None,
            &Default::default(),
            remaining,
        )
    };
    let first = hints(&devices[..1], 2048);
    let second = hints(&devices[1..], 2048);
    assert!(first.contains("dev1") && first.contains("no_current_report"));
    assert!(second.contains("dev2") && second.contains("offline"));
    assert_eq!(hints(&devices, first.len() - 1), second);
    assert_eq!(hints(&devices, first.len()), first);
    assert_eq!(
        hints(&devices, first.len() + second.len()),
        format!("{first}{second}")
    );
    assert!(hints(&devices, second.len() - 1).is_empty());
    let many = (0..100)
        .map(|_| {
            let mut value = device("a", vec![]);
            value.read_target = None;
            value
        })
        .collect::<Vec<_>>();
    assert_eq!(hints(&many, usize::MAX), first.repeat(2048 / first.len()));
}

#[test]
fn prerequisite_hints_distinguish_each_subagents_file_selection_and_directory_tool() {
    use crate::input_read_context::{ReadContextSelection, live_read::LiveReadTarget};
    use std::collections::BTreeSet;
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let name = crate::tool_names::READ_TEXT_FILE;
    let id = &registry
        .capability_for_tool(name)
        .unwrap()
        .wire
        .capability_id;
    let mut devices = [device("a", vec![id.clone()]), device("b", vec![id.clone()])];
    devices[0]
        .ready_capabilities
        .push(Capability::FileMetadataRead);
    let mut child = PersistedAgentSession::subagent_for_test(
        "child",
        "owner",
        "",
        "parent",
        &[
            crate::dynamic_run::AgentInputTarget::fixed("a".into()),
            crate::dynamic_run::AgentInputTarget::fixed("b".into()),
        ],
    );
    child.adopt_trigger(TriggerOrigin::SubAgentMailbox, "turn");
    child
        .ui_references
        .observe_request_devices(&devices, None)
        .unwrap();
    let original = ReadContextSelection {
        tool_names: vec![name.into()],
        live_targets: vec![LiveReadTarget {
            device_id: "b".into(),
            tool_name: name.into(),
            object_ref: ObjectRef {
                token: "secret".into(),
                snapshot_id: "source".into(),
                object_kind: desk_agent_protocol::computer_use::ObjectKind::File,
                expires_at: "2026-11-06T00:02:00Z".into(),
            },
            interactive_session_incarnation: "worker".into(),
            readiness_expires_at_unix_ms: 1,
        }],
        ..Default::default()
    };
    let hints = |devices: &[RequestDevice], allow, bytes| {
        let offered = if allow {
            BTreeSet::from([crate::directory_tools::REQUEST_DIRECTORY])
        } else {
            BTreeSet::new()
        };
        prerequisite_hints(
            devices,
            &child,
            registry,
            true,
            Some(&original),
            &offered,
            bytes,
        )
    };
    let text = hints(&devices, true, 2048);
    assert!(
        text.contains("dev1") && text.contains("needs_directory") && text.contains(name),
        "{text}"
    );
    assert!(
        text.contains("request_directory") && !text.contains("secret") && !text.contains("dev2"),
        "{text}"
    );
    assert!(!hints(&devices, false, 2048).contains("request_directory"));
    assert!(hints(&devices, true, 4).is_empty());
    assert!(read_tools(&devices, &child, registry, true, None).is_empty());
    assert_eq!(
        read_tools(&devices, &child, registry, true, Some(&original)).len(),
        1
    );
    use desk_agent_protocol::computer_use::{
        COMPUTER_USE_SCHEMA_VERSION, ComputerUseAdapterKind, ComputerUseAdapterRef,
        ComputerUseCapabilityReadiness, ComputerUseReadiness, ComputerUseReadinessReason as Reason,
    };
    devices[0].ready_provider_ids.clear();
    devices[0].native_readiness = Some(ComputerUseReadiness {
        schema_version: COMPUTER_USE_SCHEMA_VERSION,
        revision: 1,
        observed_at: "2026-08-31T00:00:00Z".into(),
        expires_at: "2026-08-31T00:01:00Z".into(),
        server_api_version: 1,
        os: "linux".into(),
        interactive_user_home: None,
        interactive_session_incarnation: "worker-1".into(),
        local_ceiling_revision: 1,
        unattended_command_execution: false,
        exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
        exec_identity: desk_agent_protocol::exec::ExecIdentity {
            elevated: false,
            system: false,
            root: false,
        },
        capabilities: vec![ComputerUseCapabilityReadiness {
            capability: registry
                .capability_for_tool(name)
                .unwrap()
                .required_capability,
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::FileSystem,
                version: "1".into(),
            },
            supported: true,
            ready: false,
            reason: Some(Reason::DisabledByLocalCeiling),
        }],
        context_references: vec![],
    });
    let disabled = hints(&devices, true, 2048);
    assert!(disabled.contains("policy_disabled") && !disabled.contains("request_directory"));
    devices[0].native_readiness.as_mut().unwrap().capabilities[0].reason =
        Some(Reason::AdapterUnavailable);
    assert!(hints(&devices, true, 2048).contains("adapter_unavailable"));
    for (reason, tag) in [
        (
            Reason::SupportedInstallationMissing,
            "supported_installation_missing",
        ),
        (Reason::ApplicationNotRunning, "application_not_running"),
        (Reason::AdapterMismatch, "adapter_mismatch"),
        (Reason::PermissionMissing, "system_permission_missing"),
        (Reason::NoActiveDocument, "no_active_document"),
    ] {
        devices[0].native_readiness.as_mut().unwrap().capabilities[0].reason = Some(reason);
        assert!(hints(&devices, true, 2048).contains(tag));
    }
    devices[1].online = false;
    let small = hints(&devices, true, 80);
    assert!(small.len() <= 80);
    assert!(small.contains("dev2") && !small.contains("dev1"), "{small}");
    devices[0].read_target = None;
    assert!(hints(&devices, true, 2048).contains("no_current_report"));
    devices[0].online = false;
    assert!(hints(&devices, true, 2048).contains("offline"));
}

#[test]
fn device_routing_contract_covers_the_registered_inventory() {
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    for descriptor in registry
        .providers()
        .flat_map(|p| &p.capabilities)
        .filter(|d| d.target_binding == TargetBinding::RequestDevice)
    {
        let name = descriptor.wire.tool_name.as_str();
        let (visible, required_in_multi) = match name {
            "browser_activate_element"
            | "browser_fill_form"
            | "browser_navigate_page"
            | "browser_take_snapshot"
            | "browser_upload_file"
            | "browser_wait_for"
            | "convert_document"
            | "delete_text_file"
            | "execute_ui_actions"
            | "execute_wayland_output_input"
            | "inspect_document_file"
            | "inspect_files"
            | "inspect_presentation_file"
            | "inspect_spreadsheet_cell"
            | "inspect_spreadsheets"
            | "patch_live_presentation_slide"
            | "patch_live_spreadsheet_cell"
            | "patch_presentation_copy"
            | "patch_spreadsheet_copy"
            | "preview_document"
            | "preview_spreadsheet_merge"
            | "read_text_file"
            | "replace_document_copy_body"
            | "replace_live_document_body"
            | "restore_changes"
            | "search_text_files"
            | "send_background_input"
            | "send_raw_input"
            | "update_text_file" => (false, false),
            "create_formula_workbook"
            | "create_local_message_draft"
            | "create_text_file"
            | "create_word_report"
            | "create_workbook"
            | "inspect_desktop_ui"
            | "inspect_live_document"
            | "inspect_live_presentation"
            | "inspect_live_spreadsheet"
            | "materialize_skill_bundle"
            | "read_current_screen" => (true, false),
            "browser_open_page"
            | "create_work_directory"
            | "exec_command"
            | "inspect_desktop_session"
            | "launch_application"
            | "list_applications"
            | "prepare_outlook_draft"
            | "read_container_list"
            | "read_network_ports"
            | "read_process_list"
            | "read_service_status"
            | "read_system_info"
            | "read_terminal_output" => (true, true),
            _ => panic!("Classify the device selection contract for {name}"),
        };
        for multi in [false, true] {
            let mut tool = descriptor.registered_tool();
            add_target_selector(&mut tool, multi);
            let mut spec = tool.spec;
            crate::ui_model_ids::project_tool(&mut spec);
            assert!(has_target_selector(&spec), "{name}: internal binding");
            crate::ui_model_ids::project_advertised_tool(&mut spec);
            assert_eq!(has_target_selector(&spec), visible, "{name}: visibility");
            let required = spec.parameters_schema["required"]
                .as_array()
                .is_some_and(|keys| keys.contains(&json!("target_ref")));
            assert_eq!(required, multi && required_in_multi, "{name}: required");
            let mut direct = descriptor.registered_tool();
            add_target_selector(&mut direct, multi);
            crate::ui_model_ids::project_advertised_tool(&mut direct.spec);
            assert_eq!(
                spec.parameters_schema, direct.spec.parameters_schema,
                "{name}: repeated projection"
            );
        }
    }
}

#[test]
fn calendar_actions_route_through_both_ingress_paths() {
    use crate::{
        chat::ModelTurn,
        model_input::lenient::{AgentTurnIngress, normalize_model_turn},
        seam::ModelRequest,
    };
    let mut session = session();
    session.input_revision += 1;
    session
        .bind_agent_input_targets(&["a", "b"].map(|id| crate::dynamic_run::AgentInputTarget {
            reference: format!("ref-{id}"),
            device_id: id.into(),
            member_generation: Some(1),
        }))
        .unwrap();
    for reference in ["ref-a", "ref-b", "old"] {
        session
            .ui_references
            .ensure_device_alias(reference)
            .unwrap();
    }
    let object = |id: &str, kind: &str| json!({"token":id,"snapshot_id":"desktop","object_kind":kind,"expires_at":"2030-01-01T00:00:00Z"});
    let window = object("window", "window");
    let mut observe = |device: &str, name: &str, id: &str, result: Value| {
        let mut messages = crate::result_model_ids::test_fixtures::evidence(
            name,
            id,
            json!({}),
            json!({"ReadContext":result}),
        );
        let m = messages.last_mut().unwrap();
        m.message_id = format!("receipt-{id}");
        m.tool_ok = Some(true);
        m.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);
        m.data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_object_id = Some(format!("{device}:{id}"));
        messages[1].message_id = format!("read-{id}");
        session.conversation.extend(messages.into_iter().skip(1));
    };
    observe(
        "a",
        "inspect_desktop_session",
        "apps",
        json!({"DesktopSessionInspect":{
            "session":object("session","desktop_session"),"os":"macos","interactive_session_incarnation":"worker",
            "active_application":object("calendar","application"),"active_application_name":"Calendar"
        }}),
    );
    for device in ["a", "b"] {
        observe(
            device,
            "inspect_desktop_ui",
            &format!("ui-{device}"),
            json!({"DesktopUiInspect":{
                "snapshot_id":"desktop","application_token":"calendar","adapter":{"kind":"macos_accessibility","version":"test"},"nodes":[{
                    "element_id":device,"object_ref":object(device,"ui_element"),"role":"AXButton","name":"Date","value":null,"enabled":"enabled","is_protected":false,"supported_actions":["invoke"]
                }],"owner_selectable_windows":if device=="a"{vec![json!({"object_ref":window.clone()})]}else{vec![]},"truncated":false
            }}),
        );
    }
    observe(
        "a",
        "read_current_screen",
        "capture",
        json!({"ScreenCaptureCurrent":{"window":window,
        "window_geometry":{"width_millipoints":600000,"height_millipoints":400000,"width_pixels":600,"height_pixels":400}}}),
    );
    session.observe_references().unwrap();
    for multiple in [false, true] {
        let mut session = session.clone();
        if !multiple {
            let only = session.agent_request_targets().unwrap()[0].clone();
            session.input_revision += 1;
            session.bind_agent_input_targets(&[only]).unwrap();
        }
        for (name, args) in [
            (
                "execute_ui_actions",
                json!({"application_id":"a1","steps":[{"element_id":"e1","action":{"kind":"invoke"}}]}),
            ),
            (
                "send_background_input",
                json!({"application_id":"a1","window_id":"w1","steps":[{"kind":"scroll","position":{"x":400,"y":300},"horizontal_pixels":0,"vertical_pixels":-400}]}),
            ),
        ] {
            let mut request =
                ModelRequest::text_only(vec![], crate::prompt::ResponseFormatSpec::None);
            request.tools =
                crate::result_model_ids::test_fixtures::request_device_tools(&[name], multiple);
            request.ui_references = Some(session.ui_references.clone());
            let advertised = crate::ui_model_ids::project_request(&request);
            assert!(!has_target_selector(&advertised.tools[0]));
            let resolve = |args: Value| {
                let mut manager = ModelTurn {
                    tool_calls: vec![tool(name, args.clone())],
                    ..Default::default()
                };
                let mut signal = manager.clone();
                normalize_model_turn(&mut manager, &request);
                AgentTurnIngress::capture(&request)
                    .unwrap()
                    .apply(&mut signal);
                assert_eq!(manager.tool_calls, signal.tool_calls);
                assert_eq!(
                    manager.provider_meta.normalized_inputs,
                    signal.provider_meta.normalized_inputs
                );
                let call = &manager.tool_calls[0];
                if args["target_ref"] == "dev1" {
                    assert_eq!(
                        serde_json::from_str::<Value>(&call.arguments_json).unwrap()["target_ref"],
                        "ref-a"
                    );
                    assert_eq!(
                        manager.provider_meta.normalized_inputs[&call.id].original,
                        args.to_string()
                    );
                }
                crate::ui_model_ids::resolve_session_call_with_context(call, &session, 1, None)
            };
            let mut explicit = args.clone();
            explicit["target_ref"] = json!("dev1");
            let resolved = resolve(explicit.clone()).unwrap();
            assert_eq!(resolved, resolve(args.clone()).unwrap());
            let (reference, native) = split_device_call(&resolved).unwrap();
            assert_eq!(reference, "ref-a");
            assert!(!has_device_selector(&native));
            for target in [
                json!("dev2"),
                json!("dev3"),
                json!("dev9"),
                json!(null),
                json!(""),
            ] {
                explicit["target_ref"] = target;
                assert!(resolve(explicit.clone()).is_err());
            }
            if name == "execute_ui_actions" {
                let mut mixed = args;
                mixed["steps"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"element_id":"e2","action":{"kind":"invoke"}}));
                assert!(resolve(mixed).is_err());
            }
        }
    }
}
