//! The OSS host runs an exempt command call it receives from the shared loop:
//! the result origin is frozen before anything is reserved, and the central
//! command switch keeps a replay from sending again.
use super::*;
use desk_agent_protocol::exec::ApprovalExemption;
use desk_diagnose_core::chat::{ChatMessage, ToolCall, ToolCallRef};
use desk_diagnose_core::command_confirmation::{CommandAuthority, CommandPolicyContext};
use desk_diagnose_core::seam::ToolSeam;
use desk_diagnose_core::seam::{ExecContext, ExecOutcome};
use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter};

pub(super) const DEVICE: &str = "exempt-host";
pub(super) const RUN: &str = "exempt-host-run";
const TURN: &str = "exempt-host-turn";

/// How the issuing model message is labelled.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Parent {
    Current,
    Expired,
}

pub(super) struct Host {
    pub(super) db: DatabaseConnection,
    pub(super) connections: web::Data<SharedConnectionMap>,
    pub(super) session: desk_diagnose_core::session::PersistedAgentSession,
    pub(super) call: ToolCall,
    policy: CommandPolicyContext,
    authority: CommandAuthority,
    pub(super) destination: desk_agent_protocol::data_lineage::DestinationIdentity,
}

async fn set_commands(db: &DatabaseConnection, enabled: bool) {
    let mut config = crate::model_provider::load(db).await.unwrap();
    config.exec_enabled = enabled;
    crate::model_provider::save(db, config).await.unwrap();
}

/// The host fixture and the device's receiving end.
async fn new_host(parent: Parent) -> (Host, actix_web::body::BoxBody) {
    new_host_with(
        parent,
        serde_json::json!({
            "target_ref": DEVICE, "shell": "bash", "command": "docker ps", "timeout_ms": 1000
        }),
    )
    .await
}

/// The host fixture for an exempt template call with `arguments`, and the
/// device's receiving end.
pub(super) async fn new_host_with(
    parent: Parent,
    arguments: serde_json::Value,
) -> (Host, actix_web::body::BoxBody) {
    use desk_agent_protocol::{Capability, computer_use::*};
    use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession, TurnState};
    use desk_signal_facade::model::os::OperationSystemEnum;

    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("exempt-host-fixture".into()),
            base_url: Some("http://127.0.0.1:9".into()),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131_072),
            exec_enabled: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let destination = crate::model_provider::load(&db)
        .await
        .unwrap()
        .destination_identity()
        .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    crate::device_code_store::get_or_create(&db, DEVICE)
        .await
        .unwrap();
    let peer =
        register_request_device(&connections, DEVICE, DEVICE, OperationSystemEnum::Linux).await;
    let now = desk_agent_data_store::datetime::utc_now();
    let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
    cache.remove_connection(&format!("live-{DEVICE}"));
    cache
        .update(
            &format!("live-{DEVICE}"),
            ComputerUseReadiness {
                schema_version: COMPUTER_USE_SCHEMA_VERSION,
                revision: 1,
                observed_at: now.to_rfc3339(),
                expires_at: (now
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(2),
                    ))
                .to_rfc3339(),
                server_api_version: 1,
                os: "linux".into(),
                interactive_user_home: None,
                exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                exec_identity: desk_agent_protocol::exec::ExecIdentity {
                    elevated: false,
                    system: false,
                    root: false,
                },
                interactive_session_incarnation: "desktop:worker".into(),
                local_ceiling_revision: 1,
                unattended_command_execution: false,
                unattended_desktop_actions: false,
                unattended_output_input: false,
                capabilities: vec![ComputerUseCapabilityReadiness {
                    capability: Capability::CommandRunConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::Terminal,
                        version: "1".into(),
                    },
                    supported: true,
                    ready: true,
                    reason: None,
                }],
                context_references: vec![],
            },
            desk_agent_data_store::datetime::from_database(now).unwrap(),
        )
        .unwrap();

    let user = model_bound_user_message(
        "exempt-host-input".into(),
        "List the containers".into(),
        destination.clone(),
    )
    .unwrap();
    let call = ToolCall {
        id: "exempt-host-call".into(),
        name: "command_run".into(),
        arguments_json: arguments.to_string(),
    };
    let mut proposal = ChatMessage::agent_tool_calls(
        "exempt-host-proposal",
        "",
        vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }],
    );
    proposal.data_envelope = desk_diagnose_core::model_message_labels::named_envelope(
        &desk_diagnose_core::model_content::ModelContent::builder()
            .unverified(&desk_diagnose_core::model_content::Unverified::new(
                "list containers",
            ))
            .build(),
        user.data_envelope.as_ref(),
        &call.id,
        "test_model_output",
        false,
    )
    .unwrap();
    if parent == Parent::Expired {
        proposal
            .data_envelope
            .as_mut()
            .unwrap()
            .retention
            .expires_at_unix_ms = Some(1);
    }
    proposal.turn_id = Some(TURN.into());

    let policy_revision = desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
    let mut session = PersistedAgentSession::new(
        RUN,
        "1",
        "",
        policy_revision,
        desk_agent_protocol::AgentScope {
            granted: vec![Capability::CommandRunConfirmed],
            expires_at: None,
            policy_name: None,
        },
        &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.focus_epoch.input_revision = 1;
    session.capability_disclosure.focus_input_revision = 1;
    session
        .bind_agent_request_targets(vec![DEVICE.into()])
        .unwrap();
    session.turn_state = TurnState::AwaitingApproval;
    session.current_turn_id = Some(TURN.into());
    session.lease_token = 1;
    session.conversation = vec![user, proposal];
    let policy = crate::command_policy::current(
        &db,
        &connections,
        &format!("live-{DEVICE}"),
        "1",
        &session,
        now.timestamp_millis() as u64,
    )
    .await
    .unwrap();
    let (_, canonical) = desk_diagnose_core::request_devices::command_input(&call, true).unwrap();
    let confirmation = policy.prepare(&canonical, 1).unwrap();
    assert_eq!(
        desk_diagnose_core::exec_classify::approval_exemption(&confirmation.plan),
        Some(ApprovalExemption::CommandTemplate)
    );
    // The loop's dispatch save holds the exemption record.
    session.record_command_exemption(&call.id, ApprovalExemption::CommandTemplate, &confirmation);
    crate::entity::agent_session::ActiveModel {
        conversation_id: sea_orm::Set(RUN.into()),
        actor_id: sea_orm::Set("1".into()),
        device_id: sea_orm::Set(String::new()),
        conversation_schema_version: sea_orm::Set(Some(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
        ))),
        state_json: sea_orm::Set(session.encode_json_for_storage().unwrap()),
        version: sea_orm::Set(session.version),
        lease_token: sea_orm::Set(1),
        lease_deadline: sea_orm::Set(Some(
            now + desk_agent_data_store::datetime::database_interval(
                jiff::SignedDuration::from_mins(5),
            ),
        )),
        created_at: sea_orm::Set(now),
        updated_at: sea_orm::Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let host = Host {
        db,
        connections,
        session,
        call,
        policy,
        authority: CommandAuthority::Exempt {
            confirmation: Box::new(confirmation),
            exemption: ApprovalExemption::CommandTemplate,
        },
        destination,
    };
    (host, peer.into_body())
}

impl Host {
    pub(super) fn tools(
        &self,
        destination: desk_agent_protocol::data_lineage::DestinationIdentity,
    ) -> crate::remote_tool_edge::SignalAiAgentTools {
        crate::remote_tool_edge::SignalAiAgentTools::new(
            self.db.clone(),
            desk_diagnose_core::ai_agent::ai_agent_provider_registry(),
            self.connections.clone().into_inner(),
            crate::remote_tool_edge::global_remote_tool_pending(),
            String::new(),
            String::new(),
            "1".into(),
            Some("OpenAiChatCompletions".into()),
            Some("exempt-host-fixture".into()),
            None,
            None,
            None,
            None,
            None,
            RUN.into(),
            TURN.into(),
            desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
            1,
            vec!["bash".into()],
            30_000,
        )
        .with_model_egress_policy(Some(
            desk_diagnose_core::model_egress::ModelEgressPolicy {
                destination,
                selected_source_tools: [desk_agent_protocol::tool_names::COMMAND_RUN.into()]
                    .into_iter()
                    .collect(),
                export_authorization_id: "exempt-host-export".into(),
                now_unix_ms: u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap(),
                byte_cap: desk_diagnose_core::sink_authorizer::MAX_SINK_BYTES,
                permission_resume: false,
            },
        ))
    }

    /// Run the call once through the host's selected-device seam.
    pub(super) async fn execute(
        &self,
        tools: &crate::remote_tool_edge::SignalAiAgentTools,
    ) -> Result<ExecOutcome, AgentError> {
        let ctx = ExecContext {
            agent_turn_fence: desk_diagnose_core::action_turn_fence::AgentTurnFence::for_device(
                &self.session,
                DEVICE,
            )
            .unwrap(),
            conversation_id: RUN.into(),
            turn_id: TURN.into(),
            tool_call_id: self.call.id.clone(),
            actor_id: "1".into(),
            policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
            scope: self.session.scope_snapshot.clone(),
            connection_id: None,
        };
        tools
            .execute_selected_command(&self.call, &ctx, None, &self.policy, &self.authority)
            .await
            .outcome
    }

    /// Grants, reservations, dispatch intents and exec tasks in storage.
    async fn counts(&self) -> (u64, u64, u64, u64) {
        use sea_orm::PaginatorTrait;
        (
            crate::entity::agent_capability_grant::Entity::find()
                .count(&self.db)
                .await
                .unwrap(),
            crate::entity::agent_grant_reservation::Entity::find()
                .count(&self.db)
                .await
                .unwrap(),
            crate::entity::agent_capability_dispatch_outbox::Entity::find()
                .count(&self.db)
                .await
                .unwrap(),
            crate::entity::agent_exec_task::Entity::find()
                .count(&self.db)
                .await
                .unwrap(),
        )
    }

    async fn revoke_device(&self, revoked: bool) {
        if revoked {
            crate::entity::device_code::Entity::delete_many()
                .filter(crate::entity::device_code::Column::ClientId.eq(DEVICE))
                .exec(&self.db)
                .await
                .unwrap();
        } else {
            crate::device_code_store::get_or_create(&self.db, DEVICE)
                .await
                .unwrap();
        }
    }

    /// Run the call while the device answers its one command frame.
    async fn execute_answered(
        &self,
        tools: &crate::remote_tool_edge::SignalAiAgentTools,
        device: &mut actix_web::body::BoxBody,
    ) -> Result<ExecOutcome, AgentError> {
        let (outcome, ()) = tokio::join!(
            self.execute(tools),
            answer_command(device, &self.connections, self.db.clone())
        );
        outcome
    }
}

/// Whether the device receives a frame within a short window.
pub(super) async fn device_received_frame(device: &mut actix_web::body::BoxBody) -> bool {
    tokio::time::timeout(
        std::time::Duration::from_millis(500),
        receive_device_frame_from(device),
    )
    .await
    .is_ok()
}

/// Answer the one command frame the device receives.
async fn answer_command(
    device: &mut actix_web::body::BoxBody,
    connections: &SharedConnectionMap,
    db: DatabaseConnection,
) {
    use desk_agent_protocol::edge_exec::{
        EdgeExecDisposition, EdgeExecRequestPayload, EdgeExecResultPayload,
    };
    use desk_agent_protocol::{AgentOutcome, ExecOutput, ExecOutputStreams, OperationOutput};
    use desk_signal_facade::service::EdgeExecObserver;
    let frame = receive_device_frame_from(device).await;
    assert_eq!(frame.signaling_type, SignalingType::ExecuteEdgePlan);
    let payload: serde_json::Value = frame.get_data().unwrap();
    let request: EdgeExecRequestPayload = serde_json::from_value(payload["inner"].clone()).unwrap();
    let EdgeExecRequestPayload::Agentic { plan, .. } = request;
    assert_eq!(
        plan.authorization,
        desk_agent_protocol::exec::ExecAuthorization::ApprovalExemption(
            ApprovalExemption::CommandTemplate
        )
    );
    let result = EdgeExecResultPayload {
        request_id: frame.request_id.clone(),
        disposition: EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
                started: true,
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                exit_code: Some(0),
                duration_ms: 1,
                redactions: vec![],
                streams: ExecOutputStreams::Split {
                    stdout: "EXEMPT_HOST_RECEIPT".into(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 0,
                    stderr_total_bytes: 0,
                },
                file_changes: None,
            })),
        },
    };
    let frame = SignalingModel::new(
        &frame.request_id,
        SignalingType::EdgeExecutionCompleted,
        None,
        None,
        Some(serde_json::to_value(result).unwrap()),
        None,
    );
    let source = connections
        .read()
        .await
        .current_oss_server(DEVICE)
        .unwrap()
        .clone();
    crate::agent_exec::SignalEdgeExecObserver::new(
        crate::agent_exec::global_agent_exec_pending(),
        db,
    )
    .on_edge_exec_result(&source, &frame)
    .await;
}

pub(super) static HOST_FIXTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[actix_web::test]
async fn a_failed_origin_capture_leaves_no_use_reservation_or_intent() {
    let _fixture = HOST_FIXTURE.lock().await;
    // An expired issuing message, and a model destination that differs from
    // the one the message was issued for.
    for (parent, other_destination) in [(Parent::Expired, false), (Parent::Current, true)] {
        let (host, mut device) = new_host(parent).await;
        let destination = if other_destination {
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "another-gateway".into(),
                connection_revision: 1,
                model_id: "another-model".into(),
                profile_revision: 1,
            }
        } else {
            host.destination.clone()
        };
        let tools = host.tools(destination);
        // The capture of the result origin or of the export context refuses.
        let error = host.execute(&tools).await.unwrap_err();
        let expected = if other_destination {
            "invalid original Computer Action result"
        } else {
            "invalid frozen action result provenance"
        };
        assert_eq!(error.message, expected);
        assert_eq!(host.counts().await, (0, 0, 0, 0));
        assert!(!device_received_frame(&mut device).await);
    }
}

#[actix_web::test]
async fn the_central_switch_stops_an_exempt_call_and_its_replays() {
    let _fixture = HOST_FIXTURE.lock().await;
    // Off from the start: nothing is prepared or sent.
    let (host, mut device) = new_host(Parent::Current).await;
    set_commands(&host.db, false).await;
    let tools = host.tools(host.destination.clone());
    assert!(host.execute(&tools).await.is_err());
    assert_eq!(host.counts().await, (0, 0, 0, 0));
    assert!(!device_received_frame(&mut device).await);

    // Sent once. A replay is not sent again, with the switch on or off.
    let (host, mut device) = new_host(Parent::Current).await;
    let tools = host.tools(host.destination.clone());
    assert!(matches!(
        host.execute_answered(&tools, &mut device).await,
        Ok(ExecOutcome::Executed { .. })
    ));
    assert_eq!(host.counts().await, (1, 1, 1, 1));
    assert!(host.execute(&tools).await.is_err());
    set_commands(&host.db, false).await;
    assert!(host.execute(&tools).await.is_err());
    assert_eq!(host.counts().await, (1, 1, 1, 1));
    assert!(!device_received_frame(&mut device).await);

    // Only reserved: the dispatch check refused the first attempt. With the
    // switch off the replay sends nothing; turned back on, it sends once.
    let (host, mut device) = new_host(Parent::Current).await;
    let tools = host.tools(host.destination.clone());
    host.revoke_device(true).await;
    assert!(host.execute(&tools).await.is_err());
    assert_eq!(host.counts().await, (1, 1, 0, 0));
    host.revoke_device(false).await;
    set_commands(&host.db, false).await;
    assert!(host.execute(&tools).await.is_err());
    assert_eq!(host.counts().await, (1, 1, 0, 0));
    assert!(!device_received_frame(&mut device).await);
    set_commands(&host.db, true).await;
    assert!(matches!(
        host.execute_answered(&tools, &mut device).await,
        Ok(ExecOutcome::Executed { .. })
    ));
    assert_eq!(host.counts().await, (1, 1, 1, 1));
    assert!(!device_received_frame(&mut device).await);
}

/// Answer one command frame with a receipt named after its program and
/// return the frame's authorization.
async fn answer_any_command(
    device: &mut actix_web::body::BoxBody,
    connections: &SharedConnectionMap,
    db: DatabaseConnection,
    device_id: &str,
) -> (String, desk_agent_protocol::exec::ExecAuthorization) {
    use desk_agent_protocol::edge_exec::{
        EdgeExecDisposition, EdgeExecRequestPayload, EdgeExecResultPayload,
    };
    use desk_agent_protocol::{AgentOutcome, ExecOutput, ExecOutputStreams, OperationOutput};
    use desk_signal_facade::service::EdgeExecObserver;
    let frame = receive_device_frame_from(device).await;
    assert_eq!(frame.signaling_type, SignalingType::ExecuteEdgePlan);
    let payload: serde_json::Value = frame.get_data().unwrap();
    let request: EdgeExecRequestPayload = serde_json::from_value(payload["inner"].clone()).unwrap();
    let EdgeExecRequestPayload::Agentic { plan, .. } = request;
    let receipt = if plan.program == "docker" {
        "TEMPLATE_RECEIPT"
    } else {
        "FREE_RECEIPT"
    };
    let result = EdgeExecResultPayload {
        request_id: frame.request_id.clone(),
        disposition: EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
                started: true,
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                exit_code: Some(0),
                duration_ms: 1,
                redactions: vec![],
                streams: ExecOutputStreams::Split {
                    stdout: receipt.into(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 0,
                    stderr_total_bytes: 0,
                },
                file_changes: None,
            })),
        },
    };
    let reply = SignalingModel::new(
        &frame.request_id,
        SignalingType::EdgeExecutionCompleted,
        None,
        None,
        Some(serde_json::to_value(result).unwrap()),
        None,
    );
    let source = connections
        .read()
        .await
        .current_oss_server(device_id)
        .unwrap()
        .clone();
    crate::agent_exec::SignalEdgeExecObserver::new(
        crate::agent_exec::global_agent_exec_pending(),
        db,
    )
    .on_edge_exec_result(&source, &reply)
    .await;
    (receipt.into(), plan.authorization)
}

/// One step calls a free command, then a template command. Only the free
/// command gets a card; the template command waits under its own id, and
/// after the owner's decision both run: the free one approved, the template
/// one exempt.
#[actix_web::test]
async fn a_template_command_after_a_free_one_runs_exempt_after_the_decision() {
    use crate::controller::ai_agent_session::decide_permission_on;
    use desk_agent_protocol::capability_grant::{CapabilityGrant, CapabilityGrantIssuer};
    use desk_agent_protocol::exec::ExecAuthorization;
    use desk_agent_protocol::{Capability, computer_use::*};
    use desk_signal_facade::controller::ai_agent_session::{
        PermissionDecisionBody, PermissionDecisionItemBody, PermissionItemDecisionBody,
    };
    use desk_signal_facade::model::os::OperationSystemEnum;
    use serde_json::{Value, json};

    let _fixture = HOST_FIXTURE.lock().await;
    let device_id = "mixed-selected";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    // The live turn, observer and snapshot reader may use different connections.
    let directory = tempfile::tempdir().unwrap();
    let db = crate::config::test_support::Database::connect(format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("mixed.db").display()
    ))
    .await
    .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("mixed-command-fixture".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131_072),
            exec_enabled: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    crate::device_code_store::get_or_create(&db, device_id)
        .await
        .unwrap();
    let peer = register_request_device(
        &connections,
        device_id,
        device_id,
        OperationSystemEnum::Linux,
    )
    .await;
    let now = desk_agent_data_store::datetime::utc_now();
    let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
    cache.remove_connection(&format!("live-{device_id}"));
    cache
        .update(
            &format!("live-{device_id}"),
            ComputerUseReadiness {
                schema_version: COMPUTER_USE_SCHEMA_VERSION,
                revision: 1,
                observed_at: now.to_rfc3339(),
                expires_at: (now
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(2),
                    ))
                .to_rfc3339(),
                server_api_version: 1,
                os: "linux".into(),
                interactive_user_home: None,
                exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                exec_identity: desk_agent_protocol::exec::ExecIdentity {
                    elevated: false,
                    system: false,
                    root: false,
                },
                interactive_session_incarnation: "desktop:worker".into(),
                local_ceiling_revision: 1,
                unattended_command_execution: false,
                unattended_desktop_actions: false,
                unattended_output_input: false,
                capabilities: vec![ComputerUseCapabilityReadiness {
                    capability: Capability::CommandRunConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::Terminal,
                        version: "1".into(),
                    },
                    supported: true,
                    ready: true,
                    reason: None,
                }],
                context_references: vec![],
            },
            desk_agent_data_store::datetime::from_database(now).unwrap(),
        )
        .unwrap();
    let intent = "mixed-command-conversation";
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let actor = owner.to_string();
    let run = derive_agent_conversation_key(&actor, AgentConversationScope::Personal, intent);
    let model = actix_web::rt::spawn(async move {
        capture_one_openai_request_with_reply(&listener, |_| {
            let call = |index: u32, id: &str, command: &str| {
                json!({"index":index,"id":id,"type":"function","function":{
                    "name":"command_run","arguments":json!({
                        "target_ref":"mixed-selected","shell":"bash","command":command,"timeout_ms":1000
                    }).to_string()
                }})
            };
            memory_sse(
                json!({"tool_calls":[
                    call(0, "free-call", "df -h"),
                    call(1, "template-call", "docker ps"),
                ]}),
                "tool_calls",
            )
        })
        .await;
        // The decision resumes the step; both results reach the model.
        loop {
            let mut answered = false;
            capture_one_openai_request_with_reply(&listener, |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                let messages = request["messages"].to_string();
                if messages.contains("Create a short conversation title") {
                    return memory_sse(
                        json!({"content":"{\"title\":\"Disk And Containers\"}"}),
                        "stop",
                    );
                }
                assert!(messages.contains("FREE_RECEIPT"), "{request}");
                assert!(messages.contains("TEMPLATE_RECEIPT"), "{request}");
                answered = true;
                memory_sse(json!({"content":"Checked disks and containers."}), "stop")
            })
            .await;
            if answered {
                break;
            }
        }
    });
    let roster = crate::controller::ai_agent_session::update_roster(
        &db,
        &crate::controller::ai_agent_session::AiAgentDeviceRosterBody {
            conversation: intent.into(),
            expected_revision: 0,
            target_refs: vec![device_id.into()],
        },
    )
    .await
    .unwrap();
    assert_eq!(roster.revision, 1);
    let ask = AiAgentAsk {
        question: "Check the disks and the containers".into(),
        client_message_id: "mixed-command-input".into(),
        conversation_id: Some(intent.into()),
        client_timezone: "UTC".into(),
        target_refs: vec![device_id.into()],
        ..Default::default()
    };
    tokio::time::timeout(
        SCENARIO_TIMEOUT,
        run_turn(
            connections.clone(),
            db.clone(),
            "mixed-command-transport".into(),
            "owner-browser".into(),
            String::new(),
            owner,
            String::new(),
            ask,
        ),
    )
    .await
    .unwrap();
    let snapshot = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .read_snapshot_for_subject(&run, &actor, "")
        .await
        .unwrap()
        .unwrap();
    // Only the free command has a card; nothing ran yet.
    let [permission] = snapshot.permission_requests.as_slice() else {
        panic!("expected one card: {:?}", snapshot.permission_requests)
    };
    assert_eq!(
        permission.exact_command().unwrap().proposal.command,
        "df -h"
    );
    assert_eq!(
        crate::entity::agent_exec_task::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .len(),
        0
    );
    let row = crate::entity::agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let paused =
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json).unwrap();
    let waiting = paused.awaiting_permission.as_ref().unwrap();
    assert_eq!(waiting.tool_call_id, "free-call");
    assert_eq!(waiting.pending_call_ids, ["template-call"]);
    let item = &permission.items[0];
    let decision = decide_permission_on(
        &db,
        connections.clone(),
        web::Json(PermissionDecisionBody {
            connection: None,
            conversation: None,
            session: Some(run.clone()),
            expected_run_request_id: None,
            request_id: permission.request_id.clone(),
            carrier_id: None,
            items: vec![PermissionDecisionItemBody {
                item_id: item.item_id.clone(),
                decision: PermissionItemDecisionBody::Approve {
                    resource_scope: item.resource_scope.clone(),
                    operation_scope: item.operation_scope.clone(),
                    export_destinations: vec![],
                    max_uses: 1,
                },
            }],
        }),
    )
    .await
    .unwrap();
    let decision = actix_web::body::to_bytes(decision.into_body())
        .await
        .unwrap();
    let decision: Value = serde_json::from_slice(&decision).unwrap();
    assert_eq!(decision["data"]["state"], "approved", "{decision}");
    let mut body = peer.into_body();
    let device_db = db.clone();
    let answers = tokio::time::timeout(SCENARIO_TIMEOUT, async {
        let (answers, ()) = tokio::join!(
            async {
                let first =
                    answer_any_command(&mut body, &connections, device_db.clone(), device_id).await;
                let second =
                    answer_any_command(&mut body, &connections, device_db.clone(), device_id).await;
                [first, second]
            },
            async { model.await.unwrap() },
        );
        answers
    })
    .await
    .unwrap();
    assert_eq!(
        answers[0],
        ("FREE_RECEIPT".into(), ExecAuthorization::PerAction)
    );
    assert_eq!(
        answers[1],
        (
            "TEMPLATE_RECEIPT".into(),
            ExecAuthorization::ApprovalExemption(ApprovalExemption::CommandTemplate)
        )
    );
    let issuers = crate::entity::agent_capability_grant::Entity::find()
        .all(&db)
        .await
        .unwrap()
        .iter()
        .map(|row| {
            serde_json::from_str::<CapabilityGrant>(&row.issued_payload_json)
                .unwrap()
                .issued_by
        })
        .collect::<Vec<_>>();
    assert_eq!(issuers.len(), 2);
    assert!(issuers.contains(&CapabilityGrantIssuer::UserDecision));
    assert!(issuers.contains(&CapabilityGrantIssuer::ApprovalExemption(
        ApprovalExemption::CommandTemplate
    )));
    let row = crate::entity::agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let finished =
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(finished.permission_requests.len(), 1);
    assert!(finished.command_exemptions.is_empty());
}
