use super::*;
use crate::model_preparation::ModelRequestPreparation;

struct RebuildingModel<'a> {
    recorder: Option<std::sync::Arc<super::tool_input_metrics::Recorder>>,
    requests: RefCell<Vec<ModelRequest>>,
    main_steps: std::cell::Cell<usize>,
    preparation_calls: std::cell::Cell<usize>,
    maximum: usize,
    reject_summary_candidate: bool,
    policy: Option<crate::model_egress::ModelEgressPolicy>,
    action: Option<ToolCall>,
    during_summary: Option<&'a dyn Fn()>,
}

struct AuditedGrantTools {
    inner: super::grant_exposure::GrantTools,
    label: desk_agent_protocol::data_lineage::DataEnvelope,
}
impl std::ops::Deref for AuditedGrantTools {
    type Target = super::grant_exposure::GrantTools;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
#[async_trait(?Send)]
impl ToolSeam for AuditedGrantTools {
    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        self.inner.run_read(call).await
    }

    async fn current_grant_disclosure(
        &self,
    ) -> Result<Option<crate::grant_disclosure::GrantDisclosureSnapshot>, AgentError> {
        self.inner.current_grant_disclosure().await
    }
    async fn confirm_and_exec(
        &self,
        call: &ToolCall,
        context: &crate::seam::ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        self.inner.confirm_and_exec(call, context).await
    }
    fn mutating_data_envelope(
        &self,
        call: &ToolCall,
        output: &ToolRunOutput,
    ) -> Result<Option<desk_agent_protocol::data_lineage::DataEnvelope>, AgentError> {
        crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&output.content))
                .build(),
            Some(&self.label),
            &call.id,
            &call.name,
            false,
        )
    }
}

impl RebuildingModel<'_> {
    fn body(&self, request: &ModelRequest) -> serde_json::Value {
        let projected;
        let request = if request
            .messages
            .iter()
            .any(|m| m.message_id.starts_with("receipt-capacity-"))
        {
            projected = crate::ui_model_ids::project_request(request);
            &projected
        } else {
            request
        };
        serde_json::json!({"protocol_framing": if self.policy.is_some() && request.use_case == crate::model_profile::ModelUseCase::Agent { "p".repeat(5000 * 4) } else { String::new() }, "messages": request.messages.iter().map(|message| serde_json::json!({
            "role": message.role.as_str(), "content": message.text, "tool_calls": message.tool_calls,
            "tool_call_id": message.tool_call_id,
        })).collect::<Vec<_>>(), "tools": request.tools, "max_tokens": request.caller_output_hard_cap.unwrap_or(65536)})
    }
}

#[async_trait(?Send)]
impl ModelSeam for RebuildingModel<'_> {
    fn observation_context(
        &self,
        _: crate::model_profile::ModelUseCase,
        origin: crate::model_observability::Origin,
    ) -> Option<crate::model_observability::ObservationContext> {
        use crate::model_observability::{Attribution, ObservationContext, Purpose, Surface};
        Some(ObservationContext::new(
            format!("preparation-{}", self.preparation_calls.get()),
            1000,
            Attribution::unresolved(Purpose::Agent, Surface::Agent, origin),
            self.recorder.clone()?,
        ))
    }
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request.caller_output_hard_cap.unwrap_or(65536).min(65536))
    }
    fn prepare_request(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<ModelRequestPreparation>, AgentError> {
        let count = self.preparation_calls.get();
        self.preparation_calls.set(count + 1);
        assert!(
            count < 80,
            "preparation repeated without progress: {:?} {:?}",
            request.use_case,
            request
                .messages
                .iter()
                .map(|message| (&message.message_id, message.text.len()))
                .collect::<Vec<_>>()
        );
        let authorized = self
            .policy
            .as_ref()
            .map(|policy| policy.authorize_request(request.clone()))
            .transpose()
            .map_err(|error| error.agent_error())?;
        let request = authorized
            .as_ref()
            .map_or(request, |authorized| &authorized.request);
        let mut body = self.body(request);
        if self.reject_summary_candidate
            && request.use_case == crate::model_profile::ModelUseCase::Agent
            && request
                .messages
                .iter()
                .any(|message| message.role == ChatRole::ContextSummary)
        {
            body["unavoidable_protocol_overhead"] = "x".repeat(self.maximum * 4).into();
        }
        ModelRequestPreparation::measure(&body, request, self.maximum).map(Some)
    }
    fn model_egress_policy(
        &self,
    ) -> Result<Option<crate::model_egress::ModelEgressPolicy>, AgentError> {
        Ok(self.policy.clone())
    }
    async fn context_policy(
        &self,
        _: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        crate::model_context::PinnedContextPolicy::checkpoint_summary(
            SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "context-boundary",
                "model",
                "1",
            ),
            1,
            self.maximum,
            1,
        )
        .map_err(model_context_error)
    }
    fn context_compression_provenance(
        &self,
        turn_id: &str,
        created_at: &str,
    ) -> Result<crate::model_context::CompressorProvenanceV1, AgentError> {
        let policy = crate::model_context::PinnedContextPolicy::checkpoint_summary(
            SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "context-boundary",
                "model",
                "1",
            ),
            1,
            self.maximum,
            1,
        )
        .unwrap();
        Ok(crate::model_context::CompressorProvenanceV1::for_call(
            &policy,
            1,
            format!("{:064x}", self.requests.borrow().len()),
            created_at,
            turn_id,
        ))
    }
    async fn call(
        &self,
        request: ModelRequest,
        _: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        if let Some(context) = &request.observation {
            use crate::model_observability::{CallSnapshot, ObservationPhase};
            context.call(ObservationPhase::Started, 0, 1000, CallSnapshot::default());
        }
        let authorized = self
            .policy
            .as_ref()
            .map(|policy| policy.authorize_request(request.clone()))
            .transpose()
            .map_err(|error| error.agent_error())?;
        let request = authorized
            .as_ref()
            .map_or(request.clone(), |authorized| authorized.request.clone());
        let compression =
            request.use_case == crate::model_profile::ModelUseCase::ContextCompression;
        let mut reply = if compression {
            if let Some(hook) = self.during_summary {
                hook();
            }
            let input: serde_json::Value =
                serde_json::from_str(&request.messages.last().unwrap().text).unwrap();
            let source = input["summarize_only_range"]["allowed_source_message_ids"][0]
                .as_str()
                .unwrap();
            assert!(request.compression_identity.is_some());
            answer(&serde_json::json!({"goals":[{"text":"Continue the existing requested task","source_message_ids":[source]}]}).to_string())
        } else {
            ModelRequestPreparation::verify_send(&self.body(&request), &request, self.maximum)?;
            let step = self.main_steps.get();
            self.main_steps.set(step + 1);
            if let Some(action) = &self.action {
                if step == 0 {
                    tool_use_args(&action.id, &action.name, &action.arguments_json)
                } else {
                    answer("done")
                }
            } else if step < 2 {
                tool_use(&format!("bulk-{step}"), "bulk_read")
            } else {
                answer("done")
            }
        };
        reply.provider_meta.replay = Some(crate::replay::ReplayDisposition::NotRequired {
            source_context_key: SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "context-boundary",
                "model",
                "1",
            ),
        });
        if let Some(authorized) = &authorized {
            reply.provider_meta.data_envelope = Some(
                self.policy
                    .as_ref()
                    .unwrap()
                    .derive_model_output_envelope(&reply, &authorized.input_envelopes)
                    .map_err(|error| error.agent_error())?,
            );
        }
        self.requests.borrow_mut().push(request);
        Ok(reply)
    }
}

fn seeded_history() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-20T00:00:00Z",
    );
    session.conversation.push(ChatMessage::text(
        "original-owner",
        ChatRole::User,
        "Complete the existing task without repeating completed operations",
    ));
    session.conversation.push(ChatMessage::text(
        "consumed-old-answer",
        ChatRole::Assistant,
        "old fact ".repeat(950 * 4),
    ));
    session
}

#[tokio::test]
async fn one_long_turn_can_compress_two_new_prefixes_without_replaying_tools() {
    let sess = MemSession::default();
    *sess.inner.borrow_mut() = Some(seeded_history());
    let model = RebuildingModel {
        recorder: None,
        requests: RefCell::new(vec![]),
        main_steps: std::cell::Cell::new(0),
        preparation_calls: std::cell::Cell::new(0),
        maximum: 16384,
        reject_summary_candidate: false,
        policy: None,
        action: None,
        during_summary: None,
    };
    let calls = Rc::new(RefCell::new(vec![]));
    let tools = RecordingTools {
        calls: calls.clone(),
        reply: "x".repeat(11_000 * 4),
    };
    let registry = vec![read_tool("bulk_read", Capability::SystemInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut dependencies = deps(&sess, &model, &tools, &registry, &clock);
    dependencies.system_prompt = ChatMessage::public_system(
        "system",
        format!(
            "Follow the existing task and report actual results. {}",
            "p".repeat(2_500 * 4)
        ),
    );
    let outcome = run_agent_turn(
        &dependencies,
        claim(),
        ChatMessage::text("continue", ChatRole::User, "continue"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    assert_eq!(calls.borrow().as_slice(), ["bulk_read", "bulk_read"]);
    let requests = model.requests.borrow();
    let summaries = requests
        .iter()
        .filter(|request| {
            request.use_case == crate::model_profile::ModelUseCase::ContextCompression
        })
        .collect::<Vec<_>>();
    assert_eq!(summaries.len(), 2);
    for summary in &summaries {
        assert_eq!(
            summary.context_conversation_id.as_deref(),
            Some(claim().conversation_id.as_str())
        );
    }
    assert_ne!(
        summaries[0].compression_identity,
        summaries[1].compression_identity
    );
    for request in requests
        .iter()
        .filter(|request| request.use_case == crate::model_profile::ModelUseCase::Agent)
    {
        assert_eq!(
            request
                .messages
                .iter()
                .filter(|message| message.message_id == "original-owner")
                .count(),
            1
        );
        request.preparation.as_ref().unwrap().require_fit().unwrap();
    }
}

#[tokio::test]
async fn an_unsendable_compression_candidate_never_advances_the_durable_floor() {
    let sess = MemSession::default();
    let initial = seeded_history();
    let original_state = initial.model_context_state.clone();
    *sess.inner.borrow_mut() = Some(initial);
    let model = RebuildingModel {
        recorder: None,
        requests: RefCell::new(vec![]),
        main_steps: std::cell::Cell::new(0),
        preparation_calls: std::cell::Cell::new(0),
        maximum: 16384,
        reject_summary_candidate: true,
        policy: None,
        action: None,
        during_summary: None,
    };
    let calls = Rc::new(RefCell::new(vec![]));
    let tools = RecordingTools {
        calls: calls.clone(),
        reply: "x".repeat(15_000 * 4),
    };
    let registry = vec![read_tool("bulk_read", Capability::SystemInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut dependencies = deps(&sess, &model, &tools, &registry, &clock);
    dependencies.system_prompt = ChatMessage::public_system("system", "Follow the task");
    assert!(
        run_agent_turn(
            &dependencies,
            claim(),
            ChatMessage::text("continue", ChatRole::User, "continue"),
            &mut NullTurnSink
        )
        .await
        .is_err()
    );
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(
        stored
            .model_context_state
            .entries
            .iter()
            .filter(|entry| entry.checkpoint.is_some())
            .count(),
        original_state
            .entries
            .iter()
            .filter(|entry| entry.checkpoint.is_some())
            .count()
    );
    assert_eq!(calls.borrow().len(), 1);
    assert!(
        stored
            .conversation
            .iter()
            .any(|message| message.message_id == "consumed-old-answer")
    );
}

#[tokio::test]
async fn approval_recovery_can_compress_without_reasking_or_losing_exact_arguments() {
    run_permission_compaction_case(0).await;
}

/// Revocation here only changes the grant, as in the OSS host. Manager
/// revocation also advances the session version, so its conditional save
/// rejects the checkpoint there (covered by the Manager permission store).
#[tokio::test]
async fn revocation_during_compression_commits_the_summary_but_never_executes_the_grant() {
    run_permission_compaction_case(1).await;
}

#[tokio::test]
async fn expiry_during_compression_commits_the_summary_but_never_executes_the_grant() {
    run_permission_compaction_case(2).await;
}

#[tokio::test]
async fn new_owner_input_during_compression_cannot_be_overwritten_by_the_old_candidate() {
    run_permission_compaction_case(3).await;
}

#[tokio::test]
async fn a_takeover_during_compression_keeps_the_new_holder_and_rejects_the_candidate() {
    run_permission_compaction_case(4).await;
}

#[tokio::test]
async fn an_unrelated_spent_grant_expiring_during_compression_does_not_stop_the_turn() {
    run_permission_compaction_case(5).await;
}

async fn run_permission_compaction_case(mutation: u8) {
    use crate::dynamic_run::{
        GrantRequestItem, PERMISSION_REQUEST_SCHEMA_VERSION, PermissionRequest,
        PermissionRequestState,
    };
    use desk_agent_protocol::capability_grant::{CapabilityGrantUsePolicy, CapabilityRiskTier};
    use desk_agent_protocol::data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance,
        DestinationIdentity, RetentionBoundary, Sensitivity,
    };
    use sha2::{Digest, Sha256};
    let (mut initial, providers, mut snapshot) = crate::grant_disclosure::tests::fixture();
    initial.latest_input_seq = 1;
    initial.focus_epoch.input_revision = 1;
    let descriptor = providers.capability_for_tool("launch_application").unwrap();
    let registry = vec![descriptor.registered_tool()];
    let mut scope = initial.scope_snapshot.clone();
    crate::tool_exposure::extend_candidate_scope(
        &providers,
        &registry,
        &[],
        &[],
        &mut scope.granted,
    );
    initial.scope_snapshot = scope.clone();
    let exact = r#"{"args":[],"cwd":null,"run_as_admin":false,"target":{"kind":"executable","value":"C:\\app.exe"}}"#;
    let digest = format!("{:x}", Sha256::digest(exact.as_bytes()));
    let grant = &mut snapshot.grants[0];
    grant.provider_id = providers
        .provider_for_capability(&descriptor.wire.capability_id)
        .unwrap()
        .wire
        .provider_id
        .clone();
    grant.capability_id = descriptor.wire.capability_id.clone();
    grant.tool_name = "launch_application".into();
    grant.effect = descriptor.wire.effect;
    grant.risk_tier = CapabilityRiskTier::R3;
    grant.use_policy = CapabilityGrantUsePolicy::OneShotExact;
    grant.canonical_input_digest_sha256 = Some(digest.clone());
    grant.resource_scope = vec![format!("application_input:sha256:{}", "a".repeat(64))];
    grant.operation_scope = vec!["launch_application".into()];
    initial.permission_requests.push(PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "approved-launch".into(),
        input_revision: 1,
        state: PermissionRequestState::Approved,
        items: vec![GrantRequestItem {
            command_confirmation: None,
            selected_device_target: None,
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            item_id: "launch".into(),
            provider_id: grant.provider_id.clone(),
            tool_name: grant.tool_name.clone(),
            expected_effect: grant.effect,
            resource_scope: grant.resource_scope.clone(),
            operation_scope: grant.operation_scope.clone(),
            export_destinations: vec![],
            canonical_input_json: Some(exact.into()),
            canonical_input_digest_sha256: Some(digest),
            suggested_max_uses: 1,
            reason: "Open the requested app".into(),
        }],
        created_at: "1970-01-01T00:00:00.100Z".into(),
        group: None,
    });
    snapshot.ready_capabilities = vec![descriptor.required_capability];
    let destination = DestinationIdentity::Model {
        connection_id: "test".into(),
        connection_revision: 1,
        model_id: "test".into(),
        profile_revision: 1,
    };
    initial.conversation = vec![
        ChatMessage::text(
            "original-owner",
            ChatRole::User,
            "Open the approved app and continue the original task",
        ),
        ChatMessage::text(
            "consumed-history",
            ChatRole::Assistant,
            "old fact ".repeat(2400 * 4),
        ),
    ];
    for message in &mut initial.conversation {
        let bytes = crate::model_egress::message_content_bytes(message).unwrap();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        message.data_envelope = Some(DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: format!("source-{}", message.message_id),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("blob-{}", message.message_id),
                sha256: digest.clone(),
                size_bytes: bytes.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "test-runtime".into(),
                source_tool_name: "source".into(),
                source_object_id: Some(message.message_id.clone()),
                source_envelope_ids: vec![],
            },
            sensitivity: Sensitivity::Public,
            allowed_destinations: vec![destination.clone()],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        });
    }
    let policy = crate::model_egress::ModelEgressPolicy {
        destination,
        selected_source_tools: Default::default(),
        export_authorization_id: "test-export".into(),
        now_unix_ms: 500,
        byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: true,
    };
    let bridge = crate::permission_resume::authorized_permission_resume_message(
        "permission-resume".into(),
        &policy,
        &initial.conversation[0],
    )
    .unwrap();
    let session = MemSession {
        inner: RefCell::new(Some(initial)),
        ..Default::default()
    };
    let tools = AuditedGrantTools {
        label: session.inner.borrow().as_ref().unwrap().conversation[0]
            .data_envelope
            .clone()
            .unwrap(),
        inner: super::grant_exposure::GrantTools {
            snapshot: RefCell::new(snapshot),
            reads: std::cell::Cell::new(0),
        },
    };
    if mutation == 5 {
        // An earlier one-shot grant, already used, whose lifetime ends while
        // the summary request is in flight.
        let mut spent = tools.snapshot.borrow().grants[0].clone();
        spent.grant_id = "spent-earlier".into();
        spent.remaining_uses = 0;
        spent.canonical_input_digest_sha256 = Some("b".repeat(64));
        spent.revoked_at_unix_ms = Some(600);
        tools.snapshot.borrow_mut().grants.push(spent);
    }
    let expired = std::cell::Cell::new(false);
    let advanced = std::cell::Cell::new(false);
    let new_holder_token = std::cell::Cell::new(0u64);
    let change_during_summary = || match mutation {
        1 => {
            let mut state = tools.snapshot.borrow_mut();
            state.grants[0].revoked_at_unix_ms = Some(500);
            state.grants[0].revoked_reason = Some("owner".into());
        }
        2 => expired.set(true),
        3 => {
            // The owner's newer input is written to the row, advancing its
            // version and input revision.
            let mut slot = session.inner.borrow_mut();
            let stored = slot.as_mut().unwrap();
            stored.conversation.push(ChatMessage::text(
                "newer-owner-input",
                ChatRole::User,
                "Stop and do something else",
            ));
            stored.input_revision += 1;
            stored.version += 1;
            *session.latest_revision.borrow_mut() = Some(stored.input_revision);
        }
        4 => {
            // Another holder takes the session over with a new lease token.
            let mut slot = session.inner.borrow_mut();
            let stored = slot.as_mut().unwrap();
            stored.lease_token += 1;
            stored.version += 1;
            new_holder_token.set(stored.lease_token);
            stored.conversation.push(ChatMessage::text(
                "new-holder-message",
                ChatRole::Assistant,
                "Written by the new holder",
            ));
        }
        5 => advanced.set(true),
        _ => {}
    };
    let model = RebuildingModel {
        recorder: None,
        requests: RefCell::new(vec![]),
        main_steps: std::cell::Cell::new(0),
        preparation_calls: std::cell::Cell::new(0),
        maximum: 32768,
        reject_summary_candidate: false,
        policy: Some(policy),
        action: Some(ToolCall {
            id: "launch".into(),
            name: "launch_application".into(),
            arguments_json: exact.into(),
        }),
        during_summary: if mutation != 0 {
            Some(&change_during_summary)
        } else {
            None
        },
    };
    let inventory = vec![crate::capability_availability::CapabilityAvailability {
        provider_id: tools.snapshot.borrow().grants[0].provider_id.clone(),
        capability_id: descriptor.wire.capability_id.clone(),
        tool_name: "launch_application".into(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    let clock = || {
        if expired.get() {
            "2099-01-01T00:00:00Z"
        } else if advanced.get() {
            "1970-01-01T00:00:00.700Z"
        } else {
            "1970-01-01T00:00:00.500Z"
        }
        .to_string()
    };
    let mut dependencies = deps(&session, &model, &tools, &registry, &clock);
    dependencies.provider_registry = Some(&providers);
    dependencies.capability_inventory = Some(&inventory);
    dependencies.system_prompt = ChatMessage::public_system(
        "system",
        "Continue the authorized operation in dependency order",
    );
    let mut claim = exec_claim();
    claim.current_pdp_scope = scope;
    claim.trigger_origin = crate::session::TriggerOrigin::PermissionDecision;
    let outcome =
        resume_agent_turn_after_permission(&dependencies, claim, bridge, &mut NullTurnSink).await;
    let summaries = model
        .requests
        .borrow()
        .iter()
        .filter(|request| {
            request.use_case == crate::model_profile::ModelUseCase::ContextCompression
        })
        .count();
    let checkpointed = session
        .inner
        .borrow()
        .as_ref()
        .unwrap()
        .model_context_state
        .entries
        .iter()
        .any(|entry| entry.checkpoint.is_some());
    if matches!(mutation, 1 | 3 | 4) {
        match mutation {
            1 => {
                // The summary does not depend on grants: it is committed, and
                // the revoked grant still authorizes nothing.
                assert!(
                    !matches!(&outcome, Err(error) if error.message.contains("stale_context")),
                    "{outcome:?}"
                );
                assert!(checkpointed);
            }
            3 => {
                assert!(matches!(outcome, Ok(LoopOutcome::Superseded { .. })));
                assert!(!checkpointed);
                assert!(
                    session
                        .inner
                        .borrow()
                        .as_ref()
                        .unwrap()
                        .conversation
                        .iter()
                        .any(|message| message.message_id == "newer-owner-input")
                );
            }
            _ => {
                assert_eq!(
                    outcome.unwrap_err().message,
                    "model context compression failed: stale_context"
                );
                assert!(!checkpointed);
                let stored = session.inner.borrow();
                let stored = stored.as_ref().unwrap();
                assert_eq!(stored.lease_token, new_holder_token.get());
                assert!(
                    stored
                        .conversation
                        .iter()
                        .any(|message| message.message_id == "new-holder-message")
                );
            }
        }
        assert_eq!(tools.reads.get(), 0);
        assert_eq!(summaries, 1);
        assert_eq!(tools.snapshot.borrow().grants[0].remaining_uses, 1);
        return;
    }
    if matches!(mutation, 2 | 5) {
        assert_eq!(summaries, 1);
        assert!(checkpointed);
    }
    assert_eq!(outcome.unwrap(), LoopOutcome::Answered("done".into()));
    assert_eq!(tools.reads.get(), 1);
    assert_eq!(tools.snapshot.borrow().grants[0].remaining_uses, 0);
    let requests = model.requests.borrow();
    assert!(
        requests
            .iter()
            .any(|request| request.use_case
                == crate::model_profile::ModelUseCase::ContextCompression)
    );
    let first = requests
        .iter()
        .find(|request| request.use_case == crate::model_profile::ModelUseCase::Agent)
        .unwrap();
    assert!(first.messages.iter().all(|message| {
        !message.text.contains("approved_exact_input")
            && !message.text.contains("PERMISSION CONTINUATION CHECKPOINT")
    }));
    let stored = session.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.permission_requests.len(), 1);
    assert_eq!(stored.permission_requests[0].request_id, "approved-launch");
    let restored: serde_json::Value = serde_json::from_str(
        stored.permission_requests[0].items[0]
            .canonical_input_json
            .as_ref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        restored,
        serde_json::from_str::<serde_json::Value>(exact).unwrap()
    );
}

#[tokio::test]
async fn saving_a_new_permission_request_pauses_without_starting_another_model_or_summary() {
    let session = MemSession::default();
    let mut initial = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        exec_scope(),
        "2026-06-20T00:00:00Z",
    );
    initial.latest_input_seq = 1;
    initial.input_revision = 1;
    *session.inner.borrow_mut() = Some(initial);
    let providers = crate::ai_agent::ai_agent_provider_registry()
        .with_command_policy(crate::command_confirmation::test_policy());
    let descriptor = providers
        .capability_for_tool(crate::command_confirmation::COMMAND_TOOL)
        .unwrap();
    let registry = vec![mutating_tool(
        crate::command_confirmation::COMMAND_TOOL,
        Capability::ShellExecConfirmed,
    )];
    let inventory = vec![crate::capability_availability::CapabilityAvailability {
        provider_id: providers
            .provider_for_capability(&descriptor.wire.capability_id)
            .unwrap()
            .wire
            .provider_id
            .clone(),
        capability_id: descriptor.wire.capability_id.clone(),
        tool_name: crate::command_confirmation::COMMAND_TOOL.into(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    let model = RebuildingModel {
        recorder: None,
        requests: RefCell::new(vec![]),
        main_steps: std::cell::Cell::new(0),
        preparation_calls: std::cell::Cell::new(0),
        maximum: 16384,
        reject_summary_candidate: false,
        policy: None,
        action: Some(ToolCall {
            id: "request".into(),
            name: crate::command_confirmation::COMMAND_TOOL.into(),
            arguments_json: r#"{"shell":"bash","command":"pwd","timeout_ms":10000}"#.into(),
        }),
        during_summary: None,
    };
    // The host finds no grant for the direct call, so it becomes a proposal.
    let scripted = tools(vec![ExecOutcome::GrantRequired {
        input_mismatch: false,
    }]);
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut dependencies = exec_deps(&session, &model, &scripted, &registry, &clock);
    dependencies.provider_registry = Some(&providers);
    dependencies.capability_inventory = Some(&inventory);
    dependencies.system_prompt = ChatMessage::public_system(
        "system",
        "Request required permission before running a command",
    );
    let outcome = run_agent_turn(
        &dependencies,
        exec_claim(),
        ChatMessage::text("owner", ChatRole::User, "Show the working directory"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, LoopOutcome::PermissionRequested { .. }));
    assert_eq!(model.requests.borrow().len(), 1);
    let stored = session.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.permission_requests.len(), 1);
    assert_eq!(
        stored.permission_requests[0].state,
        crate::dynamic_run::PermissionRequestState::Pending
    );
    assert!(
        stored
            .model_context_state
            .entries
            .iter()
            .all(|entry| entry.checkpoint.is_none())
    );
}

pub(super) fn append_consumed_page(
    session: &mut PersistedAgentSession,
    store: &mut MemSession,
    source: SourceContextKey,
) {
    use crate::conversation_attachment::{batch::*, model_read::*};
    // Larger than the inline limit; the page reads its first six lines.
    let line = format!("{}\n", "attachment text ".repeat(100));
    let text = line.repeat(24);
    let mut delivery = prepare_delivery(
        &DeliveryIdentity {
            conversation_id: "conv",
            actor_id: "actor",
            device_id: "device",
            message_id: "source",
            tool_call_id: "capture",
        },
        vec![OutputPart {
            name: "log".into(),
            content: PartContent::Text(text),
            source_truncated: false,
        }],
        1,
    )
    .unwrap();
    let part = delivery.attachments.remove(0);
    let input: Input = serde_json::from_value(serde_json::json!({
        "attachment_id": part.metadata.attachment_id,
        "max_bytes": line.len() * 6,
    }))
    .unwrap();
    let (body, mut receipt) =
        text_page(&part, &input, "read", 32_768, &Default::default()).unwrap();
    receipt.consumed = true;
    session
        .ui_references
        .register_attachment(&part.metadata.attachment_id, "source")
        .unwrap();
    store.attachment = Some(part);
    session.conversation.push(ChatMessage::agent_tool_calls(
        "read-call",
        "",
        vec![crate::chat::ToolCallRef {
            id: "read".into(),
            name: crate::conversation_attachment::READ_ATTACHMENT_TOOL.into(),
            arguments_json: serde_json::to_string(&input).unwrap(),
        }],
    ));
    session.conversation.last_mut().unwrap().replay_disposition =
        Some(crate::replay::ReplayDisposition::NotRequired {
            source_context_key: source,
        });
    let mut result = ChatMessage::tool_result("read-result", "read", &body);
    result.attachment_read = Some(Box::new(receipt));
    session.conversation.push(result);
}

#[tokio::test]
async fn pressure_rebuilds_the_step_and_compresses_only_if_the_receipt_still_does_not_fit() {
    #[derive(Default)]
    struct CompressionEvents(usize);
    impl TurnSink for CompressionEvents {
        fn on_text_delta(&mut self, _: &str) {}
        fn on_context_compressing(&mut self, _: &str, _: u32) {
            self.0 += 1;
        }
    }
    for (needs_summary, switched) in [(false, false), (true, false), (false, true)] {
        let mut store = MemSession::default();
        let mut session = seeded_history();
        session.surface = AgentSessionSurface::AiAgent;
        session.conversation.pop();
        session.conversation.push(ChatMessage::text(
            "previous-evidence",
            ChatRole::Assistant,
            "earlier fact ".repeat(850 * 4),
        ));
        if needs_summary {
            session.conversation.push(ChatMessage::text(
                "more-evidence",
                ChatRole::User,
                "another fact ".repeat(210 * 4),
            ));
        }
        append_consumed_page(
            &mut session,
            &mut store,
            SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "context-boundary",
                "model",
                "1",
            ),
        );
        session.conversation.push(ChatMessage::text(
            "prior-answer",
            ChatRole::Assistant,
            "Read the log",
        ));
        if switched {
            let old = crate::model_context::PinnedContextPolicy::checkpoint_summary(
                SourceContextKey::derive(
                    WireProtocol::OpenAiChatCompletions,
                    "previous",
                    "old",
                    "1",
                ),
                1,
                65536,
                1,
            )
            .unwrap();
            session
                .model_context_state
                .entries
                .push(crate::model_context::ModelContextEntry {
                    policy_key: old.key(),
                    floor_group_head_message_id: None,
                    floor_after_group_head_message_id: None,
                    checkpoint: None,
                    tools: Default::default(),
                    last_used_session_version: session.version,
                });
        }
        *store.inner.borrow_mut() = Some(session);
        let recorder = std::sync::Arc::new(super::tool_input_metrics::Recorder::default());
        let model = RebuildingModel {
            recorder: Some(recorder.clone()),
            requests: RefCell::new(vec![]),
            main_steps: std::cell::Cell::new(2),
            preparation_calls: std::cell::Cell::new(0),
            maximum: 16_384,
            reject_summary_candidate: false,
            policy: None,
            action: None,
            during_summary: None,
        };
        let tools = RecordingTools {
            calls: Default::default(),
            reply: String::new(),
        };
        let clock = || "2026-06-20T00:00:01Z".to_string();
        let mut dependencies = deps(&store, &model, &tools, &[], &clock);
        dependencies.system_prompt =
            ChatMessage::public_system("system", "Continue the requested task");
        let mut events = CompressionEvents::default();
        let result = run_agent_turn(
            &dependencies,
            claim(),
            ChatMessage::text("next", ChatRole::User, "Continue"),
            &mut events,
        )
        .await;
        if switched {
            let error = result.unwrap_err();
            assert!(
                error.message.contains("No history was removed"),
                "{error:?}"
            );
            assert_eq!(events.0, 0);
            assert!(model.requests.borrow().is_empty());
            assert!(
                !store
                    .inner
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .conversation
                    .iter()
                    .find(|m| m.message_id == "read-result")
                    .unwrap()
                    .attachment_read
                    .as_ref()
                    .unwrap()
                    .released
            );
            continue;
        }
        let result = result.unwrap();
        use crate::model_observability::{ObservationPayload, ObservationPhase};
        let observed = recorder.0.lock().unwrap();
        assert_eq!(
            observed
                .iter()
                .filter(|e| matches!(e.payload, ObservationPayload::Call(_))
                    && e.phase == ObservationPhase::Started)
                .count(),
            1 + usize::from(needs_summary)
        );
        assert!(!observed.iter().any(
            |e| matches!(&e.payload, ObservationPayload::Call(c) if c.not_started_reason.is_some())
        ));
        assert_eq!(result, LoopOutcome::Answered("done".into()));
        assert_eq!(events.0, usize::from(needs_summary));
        let requests = model.requests.borrow();
        assert_eq!(requests.len(), 1 + usize::from(needs_summary));
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.use_case == crate::model_profile::ModelUseCase::ContextCompression)
                .count(),
            usize::from(needs_summary)
        );
        assert!(requests.iter().all(|r| {
            !r.messages
                .iter()
                .any(|m| m.text.contains("attachment text attachment text"))
        }));
        if !needs_summary {
            assert!(
                requests
                    .last()
                    .unwrap()
                    .messages
                    .iter()
                    .any(|m| m.text.contains("its body was released")),
                "projected messages: {:?}",
                requests
                    .last()
                    .unwrap()
                    .messages
                    .iter()
                    .map(|m| (
                        &m.message_id,
                        m.text.len(),
                        m.text.chars().take(180).collect::<String>()
                    ))
                    .collect::<Vec<_>>()
            );
        }
        let saved = store.inner.borrow();
        assert_eq!(saved.as_ref().unwrap().current_turn_steps, 1);
        assert!(
            saved
                .as_ref()
                .unwrap()
                .conversation
                .iter()
                .find(|m| m.message_id == "read-result")
                .unwrap()
                .attachment_read
                .as_ref()
                .unwrap()
                .released
        );
    }
}

#[test]
fn pressure_release_starts_at_the_first_group_the_planner_keeps() {
    use crate::agent_loop::pressure_release_start;
    let call = |id: &str| crate::chat::ToolCallRef {
        id: id.into(),
        name: "read".into(),
        arguments_json: "{}".into(),
    };
    let conversation = vec![
        ChatMessage::text("question", ChatRole::User, "q"),
        ChatMessage::agent_tool_calls("batch", "", vec![call("a"), call("b")]),
        ChatMessage::tool_result("a-result", "a", "A"),
        ChatMessage::tool_result("b-result", "b", "B"),
        ChatMessage::text("answer", ChatRole::Assistant, "done"),
    ];
    assert_eq!(pressure_release_start(&conversation, None), 0);
    assert_eq!(
        pressure_release_start(&conversation, Some(("batch", false))),
        1
    );
    assert_eq!(
        pressure_release_start(&conversation, Some(("batch", true))),
        4
    );
    assert_eq!(
        pressure_release_start(&conversation, Some(("question", true))),
        1
    );
    assert_eq!(
        pressure_release_start(&conversation, Some(("missing", false))),
        conversation.len(),
        "an unknown floor releases nothing"
    );
}

#[test]
fn pressure_release_leaves_covered_pages_and_falls_back_on_a_rewrite_error() {
    use crate::agent_loop::release_for_pressure;
    let released = |session: &PersistedAgentSession| {
        session
            .conversation
            .iter()
            .find(|m| m.message_id == "read-result")
            .unwrap()
            .attachment_read
            .as_ref()
            .unwrap()
            .released
    };
    let source = SourceContextKey::derive(
        WireProtocol::OpenAiChatCompletions,
        "pressure",
        "model",
        "1",
    );
    let mut store = MemSession::default();
    let mut session = seeded_history();
    append_consumed_page(&mut session, &mut store, source);
    session.conversation.push(ChatMessage::text(
        "after-floor",
        ChatRole::Assistant,
        "kept",
    ));
    let protection = crate::model_context::ContextProtectionSet::default();

    // A checkpoint already covers the page: the request never carries it.
    let mut covered = session.clone();
    assert_eq!(
        release_for_pressure(
            &mut covered.conversation,
            &protection,
            Some(("after-floor", false))
        ),
        0
    );
    assert!(!released(&covered));

    // A page whose label cannot be rewritten leaves every page intact.
    let mut broken = session.clone();
    let mut orphan = broken
        .conversation
        .iter()
        .find(|m| m.message_id == "read-result")
        .unwrap()
        .clone();
    orphan.message_id = "orphan".into();
    orphan.tool_call_id = Some("missing-issuer".into());
    orphan.data_envelope = crate::model_message_labels::model_bound_user_message(
        "label".into(),
        "fixture".into(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap()
    .data_envelope;
    broken.conversation.push(orphan);
    let before = broken.conversation.clone();
    assert_eq!(
        release_for_pressure(&mut broken.conversation, &protection, None),
        0
    );
    assert_eq!(broken.conversation, before);

    // After the floor, the same page is released.
    assert_eq!(
        release_for_pressure(&mut session.conversation, &protection, None),
        1
    );
    assert!(released(&session));
}

/// A direct interactive command becomes a permission request only while the
/// owner is at hand: their own input or a decision resuming it.
#[tokio::test]
async fn an_interactive_command_is_proposed_only_while_the_owner_is_at_hand() {
    use crate::session::TriggerOrigin;
    for origin in [
        TriggerOrigin::User,
        TriggerOrigin::PermissionDecision,
        TriggerOrigin::ProposalDecision,
        TriggerOrigin::IssueSubscription,
        TriggerOrigin::WorkContinuation,
    ] {
        let session = MemSession::default();
        let mut initial = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            exec_scope(),
            "2026-06-20T00:00:00Z",
        );
        initial.latest_input_seq = 1;
        initial.input_revision = 1;
        *session.inner.borrow_mut() = Some(initial);
        let providers = crate::ai_agent::ai_agent_provider_registry()
            .with_command_policy(crate::command_confirmation::test_policy());
        let descriptor = providers
            .capability_for_tool(crate::command_confirmation::COMMAND_TOOL)
            .unwrap();
        let registry = vec![mutating_tool(
            crate::command_confirmation::COMMAND_TOOL,
            Capability::ShellExecConfirmed,
        )];
        let inventory = vec![crate::capability_availability::CapabilityAvailability {
            provider_id: providers
                .provider_for_capability(&descriptor.wire.capability_id)
                .unwrap()
                .wire
                .provider_id
                .clone(),
            capability_id: descriptor.wire.capability_id.clone(),
            tool_name: crate::command_confirmation::COMMAND_TOOL.into(),
            compiled: true,
            enabled: true,
            connected: true,
            ready: true,
            reason: None,
        }];
        let model = RebuildingModel {
            recorder: None,
            requests: RefCell::new(vec![]),
            main_steps: std::cell::Cell::new(0),
            preparation_calls: std::cell::Cell::new(0),
            maximum: 32768,
            reject_summary_candidate: false,
            policy: None,
            action: Some(ToolCall {
                id: "request".into(),
                name: crate::command_confirmation::COMMAND_TOOL.into(),
                arguments_json:
                    r#"{"shell":"bash","command":"tty","timeout_ms":10000,"io_mode":"pty"}"#.into(),
            }),
            during_summary: None,
        };
        let scripted = tools(vec![ExecOutcome::GrantRequired {
            input_mismatch: false,
        }]);
        let clock = || "2026-06-20T00:00:01Z".to_string();
        let mut dependencies = exec_deps(&session, &model, &scripted, &registry, &clock);
        dependencies.provider_registry = Some(&providers);
        dependencies.capability_inventory = Some(&inventory);
        let mut claim = exec_claim();
        claim.trigger_origin = origin;
        let outcome = run_agent_turn(
            &dependencies,
            claim,
            ChatMessage::text("owner", ChatRole::User, "Check the terminal"),
            &mut NullTurnSink,
        )
        .await;
        let stored = session.inner.borrow();
        let stored = stored.as_ref().unwrap();
        // The owner's own input, or their decision resuming it.
        if matches!(
            origin,
            TriggerOrigin::User
                | TriggerOrigin::PermissionDecision
                | TriggerOrigin::ProposalDecision
        ) {
            assert!(
                matches!(outcome, Ok(LoopOutcome::PermissionRequested { .. })),
                "{origin:?}: {outcome:?}"
            );
            let [request] = stored.permission_requests.as_slice() else {
                panic!("{origin:?}: one request")
            };
            assert!(
                request.exact_command().unwrap().is_interactive(),
                "{origin:?}"
            );
        } else {
            assert!(
                stored.permission_requests.is_empty(),
                "{origin:?}: {outcome:?}"
            );
            let refused = stored.conversation.iter().any(|message| {
                message.tool_call_id.as_deref() == Some("request")
                    && message.text.contains("need the owner's live terminal")
            }) || matches!(&outcome, Err(error) if error.message.contains("need the owner's live terminal"));
            assert!(refused, "{origin:?}: {outcome:?}");
        }
    }
}

mod capacity;

mod experiments;
