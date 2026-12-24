//! The approval path's command policy comes from the worker's current
//! readiness: an owner or AI decision on a command approved under another
//! sandbox support, execution identity or worker incarnation is refused.
use super::*;
use crate::command_policy::tests::{STANDARD_USER, approve, mark_ready_with, owner_host};
use desk_agent_protocol::exec::{
    ExecIdentity, ExecSandboxMode, ExecSandboxSupport, ExecSandboxUnsupportedReason,
};
use desk_diagnose_core::session::PersistedAgentSession;

const DEVICE: &str = "review-device";
/// The input revision the stored session's commands were requested at.
const INPUT_REVISION: u64 = 1;
const PLAN_CHANGED: &str = "the command plan, target or policy changed; request permission again";

async fn store_session(db: &DatabaseConnection) -> PersistedAgentSession {
    use crate::entity::agent_session;
    use sea_orm::{ActiveModelTrait, Set};
    let mut session = PersistedAgentSession::new(
        "review-conversation",
        SINGLE_ACCOUNT_USER_ID.to_string(),
        DEVICE,
        desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-11-17T00:00:00Z",
    );
    approve(&mut session, DEVICE, "a");
    let now = desk_agent_data_store::datetime::utc_now();
    agent_session::ActiveModel {
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(0),
        lease_token: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    session
}

#[actix_web::test]
async fn a_review_refuses_a_command_approved_under_another_readiness() {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    let session = store_session(&db).await;
    let connection_id = format!("review-host-{}", uuid::Uuid::new_v4());
    let connections = SharedConnectionMap::new_oss();
    connections.write().await.insert(
        connection_id.clone(),
        owner_host(&connection_id, DEVICE, &["bash"], Some(60_000)).await,
    );
    let subject = PendingPermissionReview {
        conversation_id: session.conversation_id.clone(),
        owner_id: session.actor_id.clone(),
        device_id: DEVICE.into(),
        target_device_id: DEVICE.into(),
        request_id: "review-request".into(),
        kind: PendingRequestKind::Permission,
    };
    let ready = |incarnation: &str, support, identity| {
        mark_ready_with(
            &connection_id,
            incarnation,
            &[desk_agent_protocol::Capability::ShellExecConfirmed],
            support,
            identity,
        )
    };
    let policy = || async {
        current_device_context(&db, &connections, &subject, jiff::Timestamp::now())
            .await
            .expect("review device context")
            .registry
            .command_policy()
            .expect("review command policy")
            .clone()
    };
    // A sandboxed command and one that runs unrestricted by request.
    let inputs = [
        serde_json::json!({"schema_version":2, "shell":"bash", "command":"touch notes.txt",
            "timeout_ms":1000}),
        serde_json::json!({"schema_version":2, "shell":"bash", "command":"touch notes.txt",
            "sandbox":false, "timeout_ms":1000}),
    ]
    .map(|input| {
        desk_diagnose_core::permission_tools::canonical_tool_permission_input_json(
            "exec_command",
            input,
        )
        .unwrap()
    });
    ready("worker-1", ExecSandboxSupport::Supported, STANDARD_USER);
    let approved_under = policy().await;
    let confirmations = inputs
        .each_ref()
        .map(|input| approved_under.prepare(input, INPUT_REVISION).unwrap());
    assert_eq!(
        confirmations.each_ref().map(|c| c.plan.sandbox_mode),
        [ExecSandboxMode::Sandboxed, ExecSandboxMode::Unrestricted]
    );

    let changes = [
        (
            "worker-1",
            ExecSandboxSupport::Unsupported(ExecSandboxUnsupportedReason::NotImplemented),
            STANDARD_USER,
        ),
        (
            "worker-1",
            ExecSandboxSupport::Supported,
            ExecIdentity {
                elevated: true,
                ..STANDARD_USER
            },
        ),
        ("worker-2", ExecSandboxSupport::Supported, STANDARD_USER),
    ];
    for (incarnation, support, identity) in changes {
        // The readiness the commands were approved under keeps them current.
        ready("worker-1", ExecSandboxSupport::Supported, STANDARD_USER);
        let unchanged = policy().await;
        for (input, confirmation) in inputs.iter().zip(&confirmations) {
            unchanged
                .revalidate(confirmation, input, INPUT_REVISION)
                .unwrap();
        }
        ready(incarnation, support, identity);
        let changed = policy().await;
        for (input, confirmation) in inputs.iter().zip(&confirmations) {
            assert_eq!(
                changed
                    .revalidate(confirmation, input, INPUT_REVISION)
                    .unwrap_err()
                    .message,
                PLAN_CHANGED,
                "{incarnation} {support:?} {identity:?}"
            );
        }
    }
}

#[actix_web::test]
async fn unavailable_invalid_decision_hands_permission_to_owner_while_policy_stays_closed() {
    use crate::agent_run_event_store::{AppendUserFollowupParams, SignalAgentRunEventStore};
    use crate::agent_session_store::SignalAgentSessionStore;
    use crate::entity::{agent_approval_delegation, agent_approval_review, agent_session};
    use desk_agent_protocol::AgentScope;
    use desk_agent_protocol::data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance,
        DestinationIdentity, RetentionBoundary, Sensitivity,
    };
    use desk_diagnose_core::approval_delegation::ApprovalDelegation;
    use desk_diagnose_core::approval_observation::{ReviewReason, ReviewTracking};
    use desk_diagnose_core::approval_review::{
        APPROVAL_REVIEW_SOURCE_PERMISSION_ITEM, APPROVAL_REVIEW_STATUS_UNAVAILABLE,
        ApprovalReviewCandidate, PendingRequestKind, candidate_sha256, permission_review_source_id,
    };
    use desk_diagnose_core::dynamic_run::{
        AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEvent, AgentRunEventKind, GrantRequestItem,
        PERMISSION_REQUEST_SCHEMA_VERSION, PermissionRequest, PermissionRequestGroup,
        PermissionRequestState, PermissionRequestedEvent,
    };
    use desk_diagnose_core::seam::{ClaimTurnParams, SessionSeam};
    use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession, TurnState};
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
    use sha2::{Digest, Sha256};

    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();

    let now = jiff::Timestamp::now();
    let ms = now.as_millisecond() as u64;
    let now_rfc3339 = desk_utils::datetime::rfc3339(now);
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let scope = AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let text = "Click Allow on the dialog";
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    let mut user_message = desk_diagnose_core::chat::ChatMessage::text(
        "user-msg",
        desk_diagnose_core::chat::ChatRole::User,
        text,
    );
    user_message.data_envelope = Some(DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "envelope-user-msg".into(),
        content: ContentRef::ImmutableBlob {
            blob_id: "message-user-msg".into(),
            sha256: digest,
            size_bytes: text.len() as u64,
            media_type: "text/plain;charset=utf-8".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "ai-agent-user".into(),
            source_tool_name: "send-message".into(),
            source_object_id: Some("user-msg".into()),
            source_envelope_ids: Vec::new(),
        },
        sensitivity: Sensitivity::UserContent,
        allowed_destinations: vec![DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        }],
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: false,
        },
    });
    SignalAgentRunEventStore::new(db.clone())
        .append_user_followup(&AppendUserFollowupParams {
            target_refs: Vec::new(),
            client_timezone: "UTC".into(),
            temporary_conversation: None,
            event_id: "input-1".into(),
            run_id: "handoff-conversation".into(),
            client_conversation_id: Some("handoff-client".into()),
            actor_id: actor_id.clone(),
            device_id: DEVICE.into(),
            surface: AgentSessionSurface::AiAgent,
            policy_revision: 0,
            current_scope: scope.clone(),
            read_context: None,
            message: user_message,
            created_at: now_rfc3339.clone(),
            entered_secret_refs: Vec::new(),
            upload_ids: Vec::new(),
            explicit_skills: Vec::new(),
            device_upload_inputs: Vec::new(),
            verified_device_uploads: Vec::new(),
        })
        .await
        .unwrap();

    let store = SignalAgentSessionStore::new(db.clone())
        .with_client_metadata(Some("handoff-client".into()), AgentSessionSurface::AiAgent);
    let mut session = store
        .claim_turn(ClaimTurnParams {
            conversation_id: "handoff-conversation".into(),
            actor_id: actor_id.clone(),
            device_id: DEVICE.into(),
            policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
            current_pdp_scope: scope,
            turn_id: "handoff-turn".into(),
            request_id: Some("request-handoff-turn".into()),
            connection_id: Some("browser-1".into()),
            trigger_origin: desk_diagnose_core::session::TriggerOrigin::User,
            now: now_rfc3339.clone(),
        })
        .await
        .unwrap();

    let make_request = |req_id: &str, item_id: &str, order: u16| PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: req_id.into(),
        input_revision: session.input_revision,
        state: PermissionRequestState::Pending,
        created_at: now_rfc3339.clone(),
        items: vec![GrantRequestItem {
            item_id: item_id.into(),
            provider_id: "desktop.session".into(),
            tool_name: "inspect_desktop_session".into(),
            expected_effect: desk_agent_protocol::capability_provider::CapabilityEffect::ReadDevice,
            resource_scope: vec!["target:current_device".into()],
            operation_scope: vec!["observe".into()],
            export_destinations: vec![],
            canonical_input_json: None,
            canonical_input_digest_sha256: None,
            command_confirmation: None,
            selected_device_target: Some(
                desk_diagnose_core::request_devices::SelectedDeviceTarget {
                    device_id: DEVICE.into(),
                    target_ref: DEVICE.into(),
                    connection_id: "host".into(),
                    readiness_revision: 1,
                },
            ),
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            suggested_max_uses: 2,
            reason: "Inspect session".into(),
        }],
        group: Some(PermissionRequestGroup {
            group_id: "handoff-group".into(),
            order,
            size: 2,
        }),
    };

    let req_handoff = make_request("req-handoff", "item-handoff", 0);
    let req_blocked = make_request("req-blocked", "item-blocked", 1);
    let mut events = Vec::new();
    for req in [req_handoff, req_blocked] {
        session.add_permission_request(req.clone()).unwrap();
        session.last_event_seq += 1;
        events.push(PermissionRequestedEvent {
            approval_mode_revision: None,
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: format!("requested-{}", req.request_id),
                run_id: session.conversation_id.clone(),
                event_seq: session.last_event_seq,
                input_revision: session.input_revision,
                kind: AgentRunEventKind::PermissionRequested,
                correlation_id: Some(req.request_id.clone()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: now_rfc3339.clone(),
            },
            request: req,
        });
    }
    store
        .save_permission_request_group(&mut session, &events)
        .await
        .unwrap();
    session.finish_turn(TurnState::Idle, now_rfc3339.clone());
    session.handled_input_seq = session.latest_input_seq;
    store.save(&mut session).await.unwrap();

    let delegation = ApprovalDelegation::new_usage_only(
        "delegation-handoff".into(),
        session.conversation_id.clone(),
        actor_id.clone(),
        DEVICE.into(),
        "owner-auth".into(),
        ms,
    )
    .unwrap();
    agent_approval_delegation::ActiveModel {
        delegation_id: Set(delegation.delegation_id.clone()),
        conversation_id: Set(delegation.conversation_id.clone()),
        actor_id: Set(delegation.owner_id.clone()),
        device_id: Set(delegation.device_id.clone()),
        state_json: Set(serde_json::to_string(&delegation).unwrap()),
        version: Set(delegation.ledger_version as i64),
        status: Set("active".into()),
        created_at: Set(ms as i64),
        updated_at: Set(ms as i64),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let connection_id = format!("handoff-host-{}", uuid::Uuid::new_v4());
    let connections = SharedConnectionMap::new_oss();
    connections.write().await.insert(
        connection_id.clone(),
        owner_host(&connection_id, DEVICE, &["bash"], Some(60_000)).await,
    );
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();

    let handoff_candidates = crate::agent_approval_store::prepare_permission_review_batch(
        &db,
        &session.conversation_id,
        &actor_id,
        DEVICE,
        "req-handoff",
        PendingRequestKind::Permission,
        &registry,
        ProductSurface::OssPersonalOwner,
        1,
        ms,
    )
    .await
    .unwrap();
    let blocked_candidates = crate::agent_approval_store::prepare_permission_review_batch(
        &db,
        &session.conversation_id,
        &actor_id,
        DEVICE,
        "req-blocked",
        PendingRequestKind::Permission,
        &registry,
        ProductSurface::OssPersonalOwner,
        1,
        ms,
    )
    .await
    .unwrap();
    assert_eq!(handoff_candidates.len(), 1);
    assert_eq!(blocked_candidates.len(), 1);

    let seed_unavailable =
        |candidate: &ApprovalReviewCandidate, req_id: &str, item_id: &str, reason: ReviewReason| {
            let source_id = permission_review_source_id(req_id, item_id).unwrap();
            let tracking = ReviewTracking::queued(
                &actor_id,
                DEVICE,
                &session.conversation_id,
                &session.conversation_id,
                &delegation.delegation_id,
                delegation.revision,
                APPROVAL_REVIEW_SOURCE_PERMISSION_ITEM,
                &source_id,
                ms as i64,
            )
            .settled(APPROVAL_REVIEW_STATUS_UNAVAILABLE, Some(reason), ms as i64);
            agent_approval_review::ActiveModel {
                candidate_id: Set(candidate.candidate_id.clone()),
                conversation_id: Set(session.conversation_id.clone()),
                actor_id: Set(actor_id.clone()),
                device_id: Set(DEVICE.into()),
                delegation_id: Set(delegation.delegation_id.clone()),
                model_config_revision: Set(1),
                source_kind: Set(APPROVAL_REVIEW_SOURCE_PERMISSION_ITEM.into()),
                source_id: Set(source_id),
                action_sha256: Set(candidate.action_sha256.clone()),
                candidate_sha256: Set(candidate_sha256(candidate).unwrap()),
                decision_json: Set(None),
                statistics_json: Set(Some(serde_json::to_string(&tracking).unwrap())),
                status: Set(APPROVAL_REVIEW_STATUS_UNAVAILABLE.into()),
                lease_epoch: Set(1),
                lease_owner: Set(None),
                lease_deadline: Set(None),
                reserved_tokens: Set(100),
                expires_at: Set(candidate.expires_at_unix_ms as i64),
                created_at: Set(ms as i64),
                updated_at: Set(ms as i64),
                ..Default::default()
            }
        };
    seed_unavailable(
        &handoff_candidates[0],
        "req-handoff",
        "item-handoff",
        ReviewReason::InvalidDecision,
    )
    .insert(&db)
    .await
    .unwrap();
    seed_unavailable(
        &blocked_candidates[0],
        "req-blocked",
        "item-blocked",
        ReviewReason::Policy,
    )
    .insert(&db)
    .await
    .unwrap();

    // 1. Only InvalidDecision is handed off; Policy remains closed.
    let handed_off = crate::agent_approval_store::handed_off_permission_request_ids_on(
        &db,
        &session.conversation_id,
        &actor_id,
        DEVICE,
        &session.permission_requests,
    )
    .await
    .unwrap();
    assert!(handed_off.contains("req-handoff"));
    assert!(!handed_off.contains("req-blocked"));

    // 2. Sweeper skips req-handoff so it cannot spin in a loop.
    let (pending, _) = crate::agent_approval_store::pending_permission_reviews(&db, 0, 64, ms)
        .await
        .unwrap();
    assert!(!pending.iter().any(|p| p.request_id == "req-handoff"));
    assert!(pending.iter().any(|p| p.request_id == "req-blocked"));

    // 3. Owner attention surfaces req-handoff even while AI delegation is active.
    let attention = crate::agent_owner_attention::list_goal_attention(&db, &actor_id, ms)
        .await
        .unwrap();
    assert!(
        attention
            .iter()
            .any(|item| item.request_id.as_deref() == Some("req-handoff")),
        "expected handed-off permission request in owner attention: {attention:?}"
    );
    assert!(
        !attention
            .iter()
            .any(|item| item.request_id.as_deref() == Some("req-blocked"))
    );

    // 4. finish_permission_review keeps req-handoff Pending for the owner instead of denying it.
    assert!(
        crate::agent_approval_store::permission_batch_hands_off_to_owner(
            &db,
            &session.conversation_id,
            &actor_id,
            DEVICE,
            &handoff_candidates,
        )
        .await
        .unwrap()
    );
    assert!(
        !crate::agent_approval_store::permission_batch_hands_off_to_owner(
            &db,
            &session.conversation_id,
            &actor_id,
            DEVICE,
            &blocked_candidates,
        )
        .await
        .unwrap()
    );
    let subject = PendingPermissionReview {
        conversation_id: session.conversation_id.clone(),
        owner_id: actor_id.clone(),
        device_id: DEVICE.into(),
        target_device_id: DEVICE.into(),
        request_id: "req-handoff".into(),
        kind: PendingRequestKind::Permission,
    };
    assert!(
        finish_permission_review(
            db.clone(),
            web::Data::new(connections),
            subject,
            handoff_candidates,
            Vec::new()
        )
        .await
    );
    let updated_row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&session.conversation_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let updated = PersistedAgentSession::decode_json(&updated_row.state_json).unwrap();
    assert_eq!(
        updated
            .permission_requests
            .iter()
            .find(|r| r.request_id == "req-handoff")
            .unwrap()
            .state,
        PermissionRequestState::Pending
    );
}
