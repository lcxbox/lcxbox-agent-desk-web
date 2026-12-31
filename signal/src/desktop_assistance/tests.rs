use super::*;
use desk_agent_protocol::ai_agent::AiAgentAsk;
use desk_agent_protocol::ai_agent::approval_mode::{AgentApprovalMode, UpdateAgentApprovalMode};
use desk_agent_protocol::desktop_assistance::{
    CollaborationExecutionScope, DesktopAssistanceAnnotation, DesktopAssistanceAnnotationKind,
    DesktopAssistanceFocusRegion,
};
use desk_diagnose_core::content_safety::ContentSafetyMode;
use desk_diagnose_core::dynamic_run::{
    GrantRequestItem, PERMISSION_REQUEST_SCHEMA_VERSION, PermissionRequest, PermissionRequestState,
};
use desk_diagnose_core::session::PersistedAgentSession;

use crate::config::test_support;
use crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;

fn minimal_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&[0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

fn insert_test_obs(
    svc: &OssDesktopAssistanceService,
    obs_id: &str,
    device_id: &str,
    root: Option<&str>,
) {
    let now = now_unix_ms();
    let mut state = svc.state.lock().unwrap();
    state.observations.insert(
        obs_id.into(),
        ActiveObservation {
            observation_id: obs_id.into(),
            owner_user_id: SINGLE_ACCOUNT_USER_ID.to_string(),
            device_id: device_id.into(),
            root_conversation_id: root.map(str::to_string),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            source_generation: 1,
            mode: DesktopAssistanceMode::ContinuousObserve,
            prompt: "check".into(),
            input_version: 1,
            frame_seq: 0,
            remaining_images: 10,
            expires_at_unix_ms: now + 60_000,
            lease_expires_at_unix_ms: now + 30_000,
            last_frame_at_unix_ms: None,
            status: DesktopAssistanceStatus::Active,
            video_source_key: Some("display-0".into()),
            approved_answers: HashMap::new(),
            last_answer_id: None,
            last_answer_text: None,
            last_answer_replays: 0,
            play_generation: 1,
            playback_revoked: false,
            playback_intervals: Vec::new(),
            active_tts_cancel: None,
            active_playback_id: None,
            active_asr_cancels: Vec::new(),
        },
    );
}

fn insert_test_live_collab(
    svc: &OssDesktopAssistanceService,
    root: &str,
    obs_id: &str,
    scope: CollaborationExecutionScope,
) {
    let mut state = svc.state.lock().unwrap();
    state.collaboration_sessions.insert(
        root.into(),
        LiveCollaborationSession {
            root_conversation_id: root.into(),
            owner_user_id: SINGLE_ACCOUNT_USER_ID.to_string(),
            device_id: "dev-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            device_connection_generation: 1,
            execution_scope: scope,
            mode_revision: 1,
            start_generation: 1,
            source_generation: 1,
            observation_id: Some(obs_id.into()),
            confirmation_binding: None,
            completed_request_ids: Default::default(),
            owner_request_ids: Default::default(),
            pending_auto_request_ids: Default::default(),
            last_completed_owner_input_version: 0,
        },
    );
}

async fn setup_db() -> DatabaseConnection {
    let db = test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    db
}

#[test]
fn capabilities_reflect_image_support_and_speech_config() {
    let svc = OssDesktopAssistanceService::default();
    let mut model = ModelProviderConfig {
        base_url: Some("https://llm.example.com".into()),
        api_key: Some("k".into()),
        model: Some("m".into()),
        supports_image_input: false,
        ..ModelProviderConfig::default()
    };
    let speech = SpeechGatewayConfig::default();

    let caps = svc.capabilities(&model, &speech);
    assert!(!caps.available);
    assert!(!caps.annotations_supported);
    assert_eq!(
        caps.unavailable_reason.as_deref(),
        Some("vision_model_image_unsupported")
    );

    let audio = SpeechGatewayConfig {
        enabled: true,
        asr_enabled: true,
        tts_enabled: true,
        base_url: Some("https://speech.example.test".into()),
        api_key: Some("test".into()),
        speech_wire_protocol: Some(
            desk_agent_protocol::speech::SpeechWireProtocol::OpenaiCompatibleV1,
        ),
        ..Default::default()
    };
    let voice = svc.capabilities(&model, &audio);
    assert!(!voice.vision_available && voice.asr_available && voice.tts_available);
    model.supports_image_input = true;
    let caps = svc.capabilities(&model, &speech);
    assert!(caps.available);
    assert!(caps.annotations_supported);
    assert!(!caps.asr_available);
    assert!(!caps.tts_available);
}

#[tokio::test]
async fn h_r1_isolation_restart_invalidation_and_mode_revision_scope_update() {
    let db = setup_db().await;
    let owner = SINGLE_ACCOUNT_USER_ID.to_string();
    let root = derive_collaboration_conversation_key(&owner, "dev-1", Some("c1")).unwrap();
    assert!(is_reserved_collaboration_key(&root));

    // Persist a collaboration root session directly via the shared helper.
    let init_req = InitCollaborationSessionRequest {
        device_id: "dev-1".into(),
        controller_connection_id: "ctrl-1".into(),
        connection_epoch: "ep-1".into(),
        execution_scope: CollaborationExecutionScope::ExplainOnly,
        approval_mode: None,
        client_conversation_id: Some("c1".into()),
        confirmed_no_review_id: None,
    };
    let now = jiff::Timestamp::now();
    let init_resp = collaboration::persist_init_collaboration_session(
        &db,
        &owner,
        &init_req,
        &root,
        &desk_utils::datetime::rfc3339(now),
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();
    assert_eq!(init_resp.mode_revision, 1);
    assert_eq!(
        init_resp.execution_scope,
        CollaborationExecutionScope::ExplainOnly
    );

    // Non-owner personal context rejected.
    let non_owner_err = collaboration::persist_init_collaboration_session(
        &db,
        "9999",
        &init_req,
        &root,
        &desk_utils::datetime::rfc3339(now),
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        non_owner_err,
        DesktopAssistanceError::Coded(DeskErrorCode::PERMISSION_ERROR, _)
    ));

    // Ordinary Agent submission rejects reserved collaboration keys.
    let bad_ask = AiAgentAsk {
        conversation_id: Some(root.clone()),
        question: "bypass".into(),
        ..Default::default()
    };
    let err = crate::ai_agent_orchestrator::owner_submission_conversation(
        &owner,
        "dev-1",
        &bad_ask,
        "req-bypass",
    )
    .unwrap_err();
    assert_eq!(
        err.kind,
        desk_agent_protocol::AgentErrorKind::PermissionDenied
    );

    // Ordinary submission rejects existing DB collaboration root even without resume flag.
    let err = crate::ai_agent_orchestrator::check_collaboration_root_access(&db, &root, false)
        .await
        .unwrap_err();
    assert_eq!(
        err.kind,
        desk_agent_protocol::AgentErrorKind::PermissionDenied
    );

    // Restart invalidation: missing in-memory binding fails closed even on resume!
    let err = crate::ai_agent_orchestrator::check_collaboration_root_access(&db, &root, true)
        .await
        .unwrap_err();
    assert_eq!(
        err.kind,
        desk_agent_protocol::AgentErrorKind::SessionUnavailable
    );
    assert_eq!(
        err.error_code,
        Some(DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED.code())
    );

    // Ordinary approval-mode preference update rejects collaboration roots.
    let pref_err = crate::agent_approval_store::save_preference(
        &db,
        &owner,
        UpdateAgentApprovalMode {
            session: root.clone(),
            expected_revision: 1,
            mode: AgentApprovalMode::NoReview,
            no_review_confirmation_id: Some("conf-1".into()),
        },
    )
    .await
    .unwrap_err();
    assert!(pref_err.to_string().contains("collaboration"));

    // Add a pending permission request to DB session and verify mode_revision bump withdraws it.
    {
        use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
        let row = crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq(&root))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let mut session = PersistedAgentSession::decode_boxed_json(&row.state_json).unwrap();
        session.input_revision = 1;
        session.focus_epoch.input_revision = 1;
        session.capability_disclosure.focus_input_revision = 1;
        session.permission_requests.push(PermissionRequest {
            schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: "perm-old".into(),
            input_revision: 1,
            state: PermissionRequestState::Pending,
            created_at: desk_utils::datetime::rfc3339(now),
            input_source: None,
            group: None,
            items: vec![GrantRequestItem {
                item_id: "i1".into(),
                provider_id: "desktop.ui_action".into(),
                tool_name: desk_diagnose_core::tool_names::DESKTOP_RUN_UI_ACTIONS.into(),
                expected_effect:
                    desk_agent_protocol::capability_provider::CapabilityEffect::MutateApplication,
                reason: "click".into(),
                suggested_max_uses: 1,
                resource_scope: vec!["res".into()],
                operation_scope: vec!["op".into()],
                export_destinations: vec![],
                canonical_input_json: None,
                canonical_input_digest_sha256: None,
                command_confirmation: None,
                selected_device_target: None,
                launch_confirmation: None,
                skill_materialize_confirmation: None,
            }],
        });
        let mut active: crate::entity::agent_session::ActiveModel = row.into();
        active.state_json = Set(session.encode_json_for_storage().unwrap());
        active.update(&db).await.unwrap();
    }

    let svc = OssDesktopAssistanceService::default();
    // Fresh service without live binding rejects scope update (restart invalidation).
    let restart_scope_err = svc
        .update_collaboration_scope(
            &db,
            &owner,
            UpdateCollaborationScopeRequest {
                root_conversation_id: root.clone(),
                device_id: "dev-1".into(),
                expected_mode_revision: 1,
                execution_scope: CollaborationExecutionScope::Executable,
                approval_mode: None,
                confirmed_no_review_id: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        restart_scope_err,
        DesktopAssistanceError::Coded(DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED, _)
    ));

    // Populate live binding and insert a stale ephemeral frame bound to mode_revision 1.
    insert_test_obs(&svc, "obs-scope", "dev-1", Some(&root));
    insert_test_live_collab(
        &svc,
        &root,
        "obs-scope",
        CollaborationExecutionScope::ExplainOnly,
    );
    {
        let now_ms = now_unix_ms();
        let mut state = svc.state.lock().unwrap();
        state
            .ephemeral_frames
            .insert(
                EphemeralFrameEntry {
                    frame_ref: EphemeralCollaborationFrameRef {
                        frame_ref_id: "ef-1".into(),
                        observation_id: "obs-scope".into(),
                        frame_seq: 1,
                        width: 640,
                        height: 360,
                        video_source_key: Some("display-0".into()),
                        expires_at_unix_ms: now_ms + 30_000,
                        request_id: "req-rev1".into(),
                    },
                    owner_user_id: owner.clone(),
                    mode_revision: 1,
                    review_status: FrameReviewStatus::Approved,
                    claimed: false,
                    bytes: vec![1, 2, 3],
                    data_url: "data:image/jpeg;base64,AQID".into(),
                },
                now_ms,
            )
            .unwrap();
    }

    let updated = svc
        .update_collaboration_scope(
            &db,
            &owner,
            UpdateCollaborationScopeRequest {
                root_conversation_id: root.clone(),
                device_id: "dev-1".into(),
                expected_mode_revision: 1,
                execution_scope: CollaborationExecutionScope::Executable,
                approval_mode: None,
                confirmed_no_review_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.mode_revision, 2);
    assert_eq!(
        updated.execution_scope,
        CollaborationExecutionScope::Executable
    );

    // Stale frame purged and pending permission withdrawn.
    assert!(
        !svc.state
            .lock()
            .unwrap()
            .ephemeral_frames
            .contains_bytes("req-rev1")
    );
    let row = {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq(&root))
            .one(&db)
            .await
            .unwrap()
            .unwrap()
    };
    let decoded = PersistedAgentSession::decode_boxed_json(&row.state_json).unwrap();
    assert_eq!(
        decoded.permission_requests[0].state,
        PermissionRequestState::Withdrawn
    );
}

#[test]
fn six_checkpoints_enforced_against_live_binding_and_frame_review_status() {
    let svc = OssDesktopAssistanceService::default();
    let root = "collab:1:dev-1:cp";
    insert_test_obs(&svc, "obs-cp", "dev-1", Some(root));
    insert_test_live_collab(
        &svc,
        root,
        "obs-cp",
        CollaborationExecutionScope::Executable,
    );

    let binding = svc
        .require_live_binding(root)
        .unwrap()
        .binding("req-cp")
        .unwrap();
    let now_ms = now_unix_ms();
    let frame_ref = EphemeralCollaborationFrameRef {
        frame_ref_id: "ef-cp".into(),
        observation_id: "obs-cp".into(),
        frame_seq: 1,
        width: 800,
        height: 600,
        video_source_key: Some("display-0".into()),
        expires_at_unix_ms: now_ms + 30_000,
        request_id: "req-cp".into(),
    };
    svc.state
        .lock()
        .unwrap()
        .ephemeral_frames
        .insert(
            EphemeralFrameEntry {
                frame_ref: frame_ref.clone(),
                owner_user_id: SINGLE_ACCOUNT_USER_ID.to_string(),
                mode_revision: 1,
                review_status: FrameReviewStatus::PendingReview,
                claimed: false,
                bytes: vec![0xFF, 0xD8],
                data_url: "data:image/jpeg;base64,/9g=".into(),
            },
            now_ms,
        )
        .unwrap();

    // Unreviewed unique frame blocks compaction (`H-R2`).
    assert!(!svc.can_compact_observation("obs-cp"));

    // PendingReview blocks egress/dispatch/resume/delivery checkpoints.
    for cp in [
        CollaborationBindingCheckpoint::ModelEgress,
        CollaborationBindingCheckpoint::ToolDispatch,
        CollaborationBindingCheckpoint::ApprovalResume,
        CollaborationBindingCheckpoint::FinalDelivery,
    ] {
        assert!(
            svc.verify_checkpoint(cp, &binding, "req-cp", Some(&frame_ref))
                .is_err()
        );
    }

    // Once approved, all 6 checkpoints pass.
    svc.state
        .lock()
        .unwrap()
        .ephemeral_frames
        .set_review_status("req-cp", FrameReviewStatus::Approved);
    assert!(svc.can_compact_observation("obs-cp"));
    for cp in [
        CollaborationBindingCheckpoint::Admit,
        CollaborationBindingCheckpoint::QueueActivate,
        CollaborationBindingCheckpoint::ModelEgress,
        CollaborationBindingCheckpoint::ToolDispatch,
        CollaborationBindingCheckpoint::ApprovalResume,
        CollaborationBindingCheckpoint::FinalDelivery,
    ] {
        svc.verify_checkpoint(cp, &binding, "req-cp", Some(&frame_ref))
            .unwrap();
    }

    // Mutated binding fails closed at every checkpoint.
    let mut altered = binding.clone();
    altered.mode_revision = 99;
    assert!(
        svc.verify_checkpoint(
            CollaborationBindingCheckpoint::ToolDispatch,
            &altered,
            "req-cp",
            Some(&frame_ref),
        )
        .is_err()
    );
}

#[test]
fn ephemeral_frame_atomic_single_claim_and_sensitive_revoke_cleanup() {
    let svc = OssDesktopAssistanceService::default();
    let owner = SINGLE_ACCOUNT_USER_ID.to_string();
    insert_test_obs(&svc, "obs-ef", "dev-1", None);
    let now_ms = now_unix_ms();
    let jpeg = minimal_jpeg(640, 360);
    svc.state
        .lock()
        .unwrap()
        .ephemeral_frames
        .insert(
            EphemeralFrameEntry {
                frame_ref: EphemeralCollaborationFrameRef {
                    frame_ref_id: "ef-claim".into(),
                    observation_id: "obs-ef".into(),
                    frame_seq: 1,
                    width: 640,
                    height: 360,
                    video_source_key: Some("display-0".into()),
                    expires_at_unix_ms: now_ms + 30_000,
                    request_id: "req-claim".into(),
                },
                owner_user_id: owner.clone(),
                mode_revision: 1,
                review_status: FrameReviewStatus::Approved,
                claimed: false,
                bytes: jpeg.clone(),
                data_url: "data:image/jpeg;base64,TEST".into(),
            },
            now_ms,
        )
        .unwrap();

    // First claim succeeds and wipes bytes; second claim fails!
    let claimed = svc
        .claim_ephemeral_frame(&owner, "obs-ef", "req-claim")
        .unwrap();
    assert_eq!(claimed.data_url, "data:image/jpeg;base64,TEST");
    assert!(
        !svc.state
            .lock()
            .unwrap()
            .ephemeral_frames
            .contains_bytes("req-claim")
    );
    assert!(
        svc.claim_ephemeral_frame(&owner, "obs-ef", "req-claim")
            .is_err()
    );

    // Insert a second frame + TTS ticket, then trigger SensitiveContentDetected revoke.
    let ticket = svc
        .issue_tts_ticket(
            &owner,
            &IssueDesktopAssistanceTtsTicketRequest {
                controller_connection_id: "ctrl-1".into(),
                connection_epoch: "ep-1".into(),
                observation_id: "obs-ef".into(),
                root_conversation_id: "root".into(),
                turn_id: "t1".into(),
                message_id: "m1".into(),
                play_generation: 1,
            },
        )
        .unwrap();
    svc.state
        .lock()
        .unwrap()
        .ephemeral_frames
        .insert(
            EphemeralFrameEntry {
                frame_ref: EphemeralCollaborationFrameRef {
                    frame_ref_id: "ef-sens".into(),
                    observation_id: "obs-ef".into(),
                    frame_seq: 2,
                    width: 640,
                    height: 360,
                    video_source_key: Some("display-0".into()),
                    expires_at_unix_ms: now_ms + 30_000,
                    request_id: "req-sens".into(),
                },
                owner_user_id: owner.clone(),
                mode_revision: 1,
                review_status: FrameReviewStatus::Approved,
                claimed: false,
                bytes: jpeg,
                data_url: "data:image/jpeg;base64,SENS".into(),
            },
            now_ms,
        )
        .unwrap();
    svc.revoke_from_device(
        "dev-1",
        &DesktopObservationStateChangedPayload {
            revocation_generation: 0,
            controller_connection_id: None,
            connection_epoch: None,
            reason: DesktopObservationRevokeReason::SensitiveContentDetected,
            ai_agent_revision: 1,
            computer_use_revision: 1,
        },
    );
    assert!(
        !svc.state
            .lock()
            .unwrap()
            .ephemeral_frames
            .contains_bytes("req-sens")
    );
    assert!(svc.consume_tts_ticket(&ticket.ticket).is_err());
}

#[test]
fn delivery_control_disabled_direct_finality_and_review_matrix() {
    let disabled = CollaborationDeliveryControl::from_mode(&ContentSafetyMode::Disabled);
    assert!(!disabled.safety_enforced);
    assert_eq!(disabled.initial_frame_status(), FrameReviewStatus::Approved);
    assert_eq!(
        disabled.evaluate_output(true, true, FrameReviewStatus::PendingReview),
        DeliveryDecision::DeliverDirect
    );
    assert!(disabled.allows_annotation_relay(FrameReviewStatus::Approved, false));
    assert!(!disabled.allows_annotation_relay(FrameReviewStatus::PendingReview, false));
    assert!(disabled.allows_annotation_relay(FrameReviewStatus::Blocked, true));

    let enabled = CollaborationDeliveryControl {
        safety_enforced: true,
    };
    assert_eq!(
        enabled.initial_frame_status(),
        FrameReviewStatus::PendingReview
    );
    // 2x2 matrix under PendingReview / Approved / Blocked
    assert_eq!(
        enabled.evaluate_output(false, false, FrameReviewStatus::PendingReview),
        DeliveryDecision::DeliverDirect
    );
    assert_eq!(
        enabled.evaluate_output(true, false, FrameReviewStatus::PendingReview),
        DeliveryDecision::HoldForReview
    );
    assert_eq!(
        enabled.evaluate_output(false, true, FrameReviewStatus::PendingReview),
        DeliveryDecision::HoldForReview
    );
    assert_eq!(
        enabled.evaluate_output(true, true, FrameReviewStatus::PendingReview),
        DeliveryDecision::HoldForReview
    );
    assert_eq!(
        enabled.evaluate_output(true, true, FrameReviewStatus::Approved),
        DeliveryDecision::DeliverDirect
    );
    assert_eq!(
        enabled.evaluate_output(true, true, FrameReviewStatus::Blocked),
        DeliveryDecision::Block
    );
    assert!(!enabled.allows_annotation_relay(FrameReviewStatus::PendingReview, false));
    assert!(enabled.allows_annotation_relay(FrameReviewStatus::Approved, false));
}

#[test]
fn h4_three_kind_input_separation_blocks_auto_update_authority_and_replay() {
    let mut live = LiveCollaborationSession {
        root_conversation_id: "collab:1:dev-1:h4".into(),
        owner_user_id: "1".into(),
        device_id: "dev-1".into(),
        controller_connection_id: "ctrl-1".into(),
        connection_epoch: "ep-1".into(),
        device_connection_generation: 1,
        execution_scope: CollaborationExecutionScope::Executable,
        mode_revision: 1,
        start_generation: 1,
        source_generation: 1,
        observation_id: Some("obs-h4".into()),
        confirmation_binding: None,
        completed_request_ids: Default::default(),
        owner_request_ids: Default::default(),
        pending_auto_request_ids: Default::default(),
        last_completed_owner_input_version: 0,
    };
    assert!(LiveCollaborationSession::grants_owner_authority(
        CollaborationInputKind::OwnerNewRequest
    ));
    assert!(LiveCollaborationSession::grants_owner_authority(
        CollaborationInputKind::OwnerFollowUp
    ));
    assert!(!LiveCollaborationSession::grants_owner_authority(
        CollaborationInputKind::AutoObservationUpdate
    ));

    live.record_request_admitted("owner-1", CollaborationInputKind::OwnerNewRequest, 5)
        .unwrap();
    live.mark_request_completed("owner-1", CollaborationInputKind::OwnerNewRequest, 5);

    // AutoObservationUpdate cannot reuse owner request_id or replay completed request.
    assert!(
        live.record_request_admitted("owner-1", CollaborationInputKind::AutoObservationUpdate, 6)
            .is_err()
    );
    // AutoObservationUpdate cannot precede completed owner input_version.
    assert!(
        live.record_request_admitted(
            "auto-stale",
            CollaborationInputKind::AutoObservationUpdate,
            4
        )
        .is_err()
    );
    // Fresh non-replaying AutoObservationUpdate is allowed (without owner authority).
    live.record_request_admitted("auto-ok", CollaborationInputKind::AutoObservationUpdate, 5)
        .unwrap();
    live.mark_request_completed("auto-ok", CollaborationInputKind::AutoObservationUpdate, 5);
    assert!(
        live.record_request_admitted("auto-ok", CollaborationInputKind::AutoObservationUpdate, 6)
            .is_err()
    );
}

#[test]
fn h7_utterance_overlap_downgrades_auto_submit_and_prose_filter_strips_secrets() {
    let svc = OssDesktopAssistanceService::default();
    let owner = SINGLE_ACCOUNT_USER_ID.to_string();
    insert_test_obs(&svc, "obs-tts", "dev-1", None);
    svc.record_approved_answer("obs-tts", "ans-1".into(), "Please check button OK".into());

    let now = now_unix_ms();
    {
        let mut state = svc.state.lock().unwrap();
        let obs = state.observations.get_mut("obs-tts").unwrap();
        obs.record_playback_interval(PlaybackInterval {
            play_generation: 1,
            start_ms: now - 1000,
            end_ms: now + 1000,
            paused: false,
        });
    }
    // Overlapping utterance is downgraded to non-auto-submit.
    let overlapped = svc.store_utterance_with_window(
        &owner,
        Some("obs-tts".into()),
        "confirm".into(),
        200,
        now - 100,
        now + 100,
    );
    assert!(!overlapped.allow_auto_submit);

    // Well-separated utterance may auto-submit.
    let separated = svc.store_utterance_with_window(
        &owner,
        Some("obs-tts".into()),
        "next step".into(),
        200,
        now + 5_000,
        now + 5_200,
    );
    assert!(separated.allow_auto_submit);

    // StreamingProseFilter strips `<secret:...>` and `desktop_assist_meta`.
    let sentences = OssDesktopAssistanceService::split_speakable_sentences(
        "Click <secret:pw1> now! Then verify status.\n```desktop_assist_meta\n{\"annotations\":[]}\n```",
    );
    assert_eq!(sentences.len(), 2);
    assert!(!sentences[0].text.contains("secret"));
    assert!(
        !sentences
            .iter()
            .any(|s| s.text.contains("desktop_assist_meta"))
    );
}

#[test]
fn explain_only_filters_tools_blocks_delegation_and_command_exemption() {
    let mut questions = desk_diagnose_core::owner_question::registry();
    filter_tools_for_collaboration_scope(CollaborationExecutionScope::ExplainOnly, &mut questions);
    strip_indirect_delegation_tools(&mut questions);
    assert_eq!(questions.len(), 1);
    assert_eq!(
        questions[0].name(),
        desk_diagnose_core::tool_names::ASK_USER
    );

    let mut tools = desk_diagnose_core::read_tools::read_tool_registry();
    let initial = tools.len();
    filter_tools_for_collaboration_scope(CollaborationExecutionScope::ExplainOnly, &mut tools);
    assert!(tools.len() <= initial);
    assert!(
        tools
            .iter()
            .all(|t| t.effect == desk_diagnose_core::registry::ToolEffect::ReadOnly)
    );

    let mut session = PersistedAgentSession::new(
        "collab:1:dev-1:s",
        "1",
        "dev-1",
        1,
        desk_agent_protocol::AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: None,
        },
        "2026-12-30T00:00:00Z",
    );
    session.collaboration_root = Some(desk_diagnose_core::session::CollaborationRootMeta {
        device_id: "dev-1".into(),
        execution_scope: CollaborationExecutionScope::ExplainOnly,
        mode_revision: 1,
        start_generation: 1,
        confirmed_no_review_id: None,
    });
    assert!(!allows_indirect_delegation_for_session(&session));
    assert!(!allows_command_template_exemption_for_session(
        &session, true
    ));

    session.collaboration_root.as_mut().unwrap().execution_scope =
        CollaborationExecutionScope::Executable;
    assert!(!allows_indirect_delegation_for_session(&session));
    assert!(allows_command_template_exemption_for_session(
        &session, true
    ));
    assert!(!allows_command_template_exemption_for_session(
        &session, false
    ));
}

#[test]
fn image_input_preflight_helper_merges_collaboration_requirement() {
    use desk_diagnose_core::model_capability::{ModelCapabilities, ModelRequirements};
    let req = crate::model_dial::merge_collaboration_image_requirement(
        ModelRequirements::TEXT_ONLY,
        true,
    );
    assert!(req.image_input);
    assert!(!ModelCapabilities { image_input: false }.satisfies(req));
    assert!(ModelCapabilities { image_input: true }.satisfies(req));
    assert!(
        !crate::model_dial::merge_collaboration_image_requirement(
            ModelRequirements::TEXT_ONLY,
            false
        )
        .image_input
    );
}

#[test]
fn tts_ticket_is_single_use_and_annotation_relay_blocks_unapproved_payloads() {
    let svc = OssDesktopAssistanceService::default();
    let owner = SINGLE_ACCOUNT_USER_ID.to_string();
    insert_test_obs(&svc, "obs-t", "dev-1", None);
    let ticket = svc
        .issue_tts_ticket(
            &owner,
            &IssueDesktopAssistanceTtsTicketRequest {
                controller_connection_id: "ctrl-1".into(),
                connection_epoch: "ep-1".into(),
                observation_id: "obs-t".into(),
                root_conversation_id: "r1".into(),
                turn_id: "turn-1".into(),
                message_id: "msg-1".into(),
                play_generation: 1,
            },
        )
        .unwrap();
    let consumed = svc.consume_tts_ticket(&ticket.ticket).unwrap();
    assert_eq!(consumed.turn_id, "turn-1");
    assert_eq!(consumed.message_id, "msg-1");
    assert!(svc.consume_tts_ticket(&ticket.ticket).is_err());

    // Pending annotation relay fails closed before touching network.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let connections = SharedConnectionMap::default();
    let err = rt
        .block_on(svc.display_collaboration_annotation(
            &connections,
            &owner,
            "obs-t",
            FrameReviewStatus::PendingReview,
            DisplayCollaborationAnnotationPayload {
                owner_user_id: owner.clone(),
                controller_connection_id: "ctrl-1".into(),
                connection_epoch: "ep-1".into(),
                video_source_key: "display-0".into(),
                display_key: "primary".into(),
                source_generation: 1,
                ttl_ms: 4000,
                annotations: vec![DesktopAssistanceAnnotation {
                    id: "a1".into(),
                    order: 1,
                    kind: DesktopAssistanceAnnotationKind::Box,
                    label: "OK".into(),
                    x: 10,
                    y: 10,
                    width: 50,
                    height: 30,
                }],
                clear: false,
            },
        ))
        .unwrap_err();
    assert!(matches!(
        err,
        DesktopAssistanceError::Coded(DeskErrorCode::AI_CONTENT_BLOCKED, _)
    ));

    // Focus region validation still rejects out-of-bounds rectangles.
    assert!(
        DesktopAssistanceFocusRegion {
            x: 900,
            y: 100,
            width: 200,
            height: 50,
        }
        .validate()
        .is_err()
    );

    // PendingAnnotationDisplayStore completes only for matching device connection id.
    let rx = svc
        .pending_annotations()
        .register("req-665".into(), "dev-conn-1".into());
    assert!(!svc.pending_annotations().complete(
        "req-665",
        "wrong-conn",
        CollaborationAnnotationDisplayedPayload {
            applied: true,
            reason: None,
        },
    ));
    assert!(svc.pending_annotations().complete(
        "req-665",
        "dev-conn-1",
        CollaborationAnnotationDisplayedPayload {
            applied: true,
            reason: None,
        },
    ));
    assert!(rt.block_on(rx).unwrap().applied);
}

#[test]
fn utterance_is_single_use_and_short_readback_is_not_suppressed() {
    let svc = OssDesktopAssistanceService::default();
    let u = svc.store_utterance("u-1", Some("obs-1".into()), "3759".into(), 420);
    assert!(u.allow_auto_submit);
    let mut state = svc.state.lock().unwrap();
    assert!(
        take_utterance(
            &mut state,
            "u-1",
            Some("obs-1"),
            &u.utterance_id,
            now_unix_ms()
        )
        .is_ok()
    );
    assert!(
        take_utterance(
            &mut state,
            "u-1",
            Some("obs-1"),
            &u.utterance_id,
            now_unix_ms()
        )
        .is_err()
    );
}

#[actix_web::test]
async fn end_to_end_collaboration_intake_frame_claim_scope_prose_and_restart_fail_closed() {
    use actix_web::body::MessageBody;
    use desk_agent_protocol::ai_agent::AiAgentEvent;
    use desk_agent_protocol::desktop_assistance::{
        CollaborationAskContext, DesktopAssistanceTrigger,
    };
    use desk_diagnose_core::desktop_assistance::validate_jpeg_bytes;
    use desk_signal_facade::model::auth_context::{AuthContext, AuthKind};
    use desk_signal_facade::model::peer::{PeerInfo, ServerRegistration, SignalingPeer};
    use desk_signal_facade::model::signal::RemoteDeskTypeEnum;
    use std::pin::Pin;

    let db = setup_db().await;
    let owner = SINGLE_ACCOUNT_USER_ID.to_string();
    let svc = OssDesktopAssistanceService::default();
    let connections = Arc::new(SharedConnectionMap::new_oss());

    // Build real in-process WS connections for controller browser and target host.
    async fn ws_pair() -> (actix_web::body::BoxBody, actix_ws::Session) {
        let req = actix_web::test::TestRequest::get()
            .insert_header(("upgrade", "websocket"))
            .insert_header(("connection", "upgrade"))
            .insert_header(("sec-websocket-version", "13"))
            .insert_header(("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="))
            .to_http_request();
        let payload = <actix_web::web::Payload as actix_web::FromRequest>::from_request(
            &req,
            &mut actix_web::dev::Payload::None,
        )
        .await
        .unwrap();
        let (resp, session, _) = actix_ws::handle(&req, payload).unwrap();
        (resp.into_body(), session)
    }
    async fn next_ws_text(body: &mut actix_web::body::BoxBody) -> String {
        let bytes = tokio::time::timeout(
            Duration::from_secs(2),
            futures_util::future::poll_fn(|cx| Pin::new(&mut *body).poll_next(cx)),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        let offset = match bytes[1] & 0x7f {
            126 => 4,
            127 => 10,
            _ => 2,
        };
        String::from_utf8(bytes[offset..].to_vec()).unwrap()
    }

    let (_ctrl_body, ctrl_ws) = ws_pair().await;
    let (ctrl_client_id, ctrl_model) = SignalingPeer {
        version_info: None,
        peer: PeerInfo {
            remote_desk_type: RemoteDeskTypeEnum::Browser,
            operation_system: Default::default(),
            display_name: None,
        },
        server: None,
    }
    .into_connection_model("ctrl-1".into(), None);
    let ctrl_state = ConnectionState {
        lifecycle: Default::default(),
        client_id: ctrl_client_id,
        model: ctrl_model.into(),
        session: Arc::new(tokio::sync::RwLock::new(ctrl_ws)),
        terminal_connection_ids: Default::default(),
        request_callback_map: Default::default(),
        device_code: None,
        auth_context: AuthContext {
            auth_kind: AuthKind::CookieAuth,
            ..Default::default()
        },
    };

    let (mut dev_body, dev_ws) = ws_pair().await;
    let (dev_client_id, dev_model) = SignalingPeer {
        version_info: None,
        peer: PeerInfo {
            remote_desk_type: RemoteDeskTypeEnum::Server,
            operation_system: Default::default(),
            display_name: None,
        },
        server: Some(ServerRegistration {
            client_id: "dev-1".into(),
            exec_capabilities: Default::default(),
            ai_agent_settings: desk_agent_protocol::ai_agent::AiAgentSettings {
                revision: 1,
                enabled: true,
            },
        }),
    }
    .into_connection_model("dev-conn-1".into(), None);
    let dev_state = ConnectionState {
        lifecycle: Default::default(),
        client_id: dev_client_id,
        model: dev_model.into(),
        session: Arc::new(tokio::sync::RwLock::new(dev_ws)),
        terminal_connection_ids: Default::default(),
        request_callback_map: Default::default(),
        device_code: None,
        auth_context: AuthContext {
            auth_kind: AuthKind::TokenAuth,
            ..Default::default()
        },
    };
    {
        let mut map = connections.write().await;
        map.insert("ctrl-1".into(), ctrl_state);
        map.insert("dev-conn-1".into(), dev_state);
    }

    let desktop_observer = SignalDesktopObservationObserver::new(svc.clone(), connections.clone());
    let device = connections.read().await.get("dev-conn-1").unwrap().clone();
    let wrong_peer = connections.read().await.get("ctrl-1").unwrap().clone();
    let pending_verify = svc.pending_verify();
    let responder = actix_web::rt::spawn(async move {
        for _ in 0..13 {
            let raw = next_ws_text(&mut dev_body).await;
            let frame: SignalingModel = serde_json::from_str(&raw).unwrap();
            if frame.signaling_type == SignalingType::InterruptDesktopActions {
                use desk_agent_protocol::desktop_assistance::{
                    DesktopActionsInterruptedPayload, InterruptDesktopActionsPayload,
                };
                let stamped = frame
                    .get_data::<desk_agent_protocol::authz::AuthorizedControlPayload<
                        InterruptDesktopActionsPayload,
                    >>()
                    .unwrap();
                stamped
                    .authz
                    .validate(
                        &frame.request_id,
                        "dev-1",
                        &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                    )
                    .unwrap();
                let msg = stamped.inner;
                assert!(!msg.scope_only);
                assert_eq!(msg.binding.control_revision, 0);
                let reply = SignalingModel::new(
                    &frame.request_id,
                    SignalingType::DesktopActionsInterrupted,
                    None,
                    None,
                    Some(
                        serde_json::to_value(DesktopActionsInterruptedPayload { applied: true })
                            .unwrap(),
                    ),
                    None,
                );
                desktop_observer
                    .on_desktop_actions_interrupted(&wrong_peer, &reply)
                    .await;
                assert!(
                    desktop_observer
                        .service
                        .interrupts
                        .lock()
                        .unwrap()
                        .contains_key(&frame.request_id)
                );
                desktop_observer
                    .on_desktop_actions_interrupted(&device, &reply)
                    .await;
                continue;
            }
            if frame.signaling_type == SignalingType::VerifyDesktopObservation {
                pending_verify.complete(
                    &frame.request_id,
                    "dev-conn-1",
                    DesktopObservationVerifiedPayload {
                        revocation_generation: 0,
                        controller_connection_id: "ctrl-1".into(),
                        connection_epoch: "ep-1".into(),
                        allowed: true,
                        reason: None,
                        video_source_key: Some("display-0".into()),
                        ai_agent_revision: 1,
                        computer_use_revision: 1,
                    },
                );
            }
        }
    });

    let model_cfg = ModelProviderConfig {
        base_url: Some("https://llm.example.com".into()),
        api_key: Some("k".into()),
        model: Some("vision-m".into()),
        supports_image_input: true,
        ..ModelProviderConfig::default()
    };
    let speech_cfg = SpeechGatewayConfig::default();

    {
        use desk_agent_protocol::desktop_assistance::{DesktopInput, DesktopPreviewRequest};
        let root = desk_diagnose_core::conversation_key::derive_conversation_key(
            &owner,
            "dev-1",
            Some("regular"),
            "",
        );
        let permit = svc
            .preview_with_model(
                &db,
                &connections,
                &owner,
                DesktopPreviewRequest {
                    device_id: "dev-1".into(),
                    controller_connection_id: "ctrl-1".into(),
                    connection_epoch: "ep-1".into(),
                    conversation_id: "regular".into(),
                },
                &model_cfg,
            )
            .await
            .unwrap();
        assert_eq!(
            permit.expires_at_unix_ms,
            svc.state.lock().unwrap().observations[&permit.observation_id].lease_expires_at_unix_ms
        );
        let meta = SubmitDesktopAssistanceFrameRequest {
            observation_id: permit.observation_id.clone(),
            request_id: "regular-1".into(),
            input_kind: CollaborationInputKind::OwnerNewRequest,
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            frame_seq: 1,
            input_version: 1,
            trigger: DesktopAssistanceTrigger::Initial,
            prompt_override: None,
            utterance_id: None,
            width: 640,
            height: 360,
            include_annotations: false,
            user_focus_region: Some(DesktopAssistanceFocusRegion {
                x: 1,
                y: 2,
                width: 300,
                height: 200,
            }),
        };
        let jpeg = || validate_jpeg_bytes(&minimal_jpeg(640, 360)).unwrap();
        let upload =
            |r| svc.submit_preview(&owner, &connections, &model_cfg, &speech_cfg, r, jpeg());
        let receipt = upload(meta.clone()).await.unwrap();
        assert_eq!(receipt, upload(meta.clone()).await.unwrap());
        assert!(
            upload(SubmitDesktopAssistanceFrameRequest {
                user_focus_region: None,
                ..meta
            })
            .await
            .is_err()
        );
        let input = DesktopInput {
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            mode_revision: 0,
            control_revision: 0,
            frame_ref_id: Some(receipt.frame_ref.frame_ref_id),
            utterance_id: None,
        };
        assert!(
            svc.admit_desktop(
                &db,
                &connections,
                &owner,
                "dev-1",
                "other",
                &input,
                "regular-1",
                true
            )
            .await
            .is_err()
        );
        let queued = svc
            .admit_desktop(
                &db,
                &connections,
                &owner,
                "dev-1",
                &root,
                &input,
                "regular-1",
                false,
            )
            .await
            .unwrap();
        assert!(queued.ephemeral_image_data_url().is_none());
        let guard = svc
            .admit_desktop(
                &db,
                &connections,
                &owner,
                "dev-1",
                &root,
                &input,
                "regular-1",
                true,
            )
            .await
            .unwrap();
        assert!(guard.ephemeral_image_data_url().is_some());
        assert_eq!(guard.ctx.user_focus_region.unwrap().width, 300);
        let first_message = desk_diagnose_core::model_message_labels::model_bound_user_message(
            "regular-1".into(),
            "Explain the selected area".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "conn-1".into(),
                connection_revision: 1,
                model_id: "vision-m".into(),
                profile_revision: 1,
            },
        )
        .unwrap();
        let request = desk_diagnose_core::seam::ModelRequest::text_only(
            vec![first_message],
            desk_diagnose_core::prompt::ResponseFormatSpec::None,
        );
        let mut outbound = request.clone();
        let expiry = guard.pending_frame().unwrap().expires_at_unix_ms;
        {
            let state = svc.state.lock().unwrap();
            for (time, valid) in [(expiry - 1, true), (expiry, false), (expiry + 1, false)] {
                assert_eq!(
                    state
                        .desktop
                        .check(&guard.binding, guard.pending_frame(), time)
                        .is_ok(),
                    valid,
                );
            }
        }
        guard.project_model_request(&mut outbound).unwrap();
        assert_eq!(outbound.messages[0].image_data_urls.len(), 1);
        assert!(outbound.messages[0].text.contains("width=300"));
        guard.clear_ephemeral_image();
        let mut next = request.clone();
        guard.project_model_request(&mut next).unwrap();
        assert!(next.messages[0].image_data_urls.is_empty());
        assert_eq!(next.messages[0].text, request.messages[0].text);
        assert!(
            svc.admit_desktop(
                &db,
                &connections,
                &owner,
                "dev-1",
                &root,
                &input,
                "regular-1",
                true
            )
            .await
            .is_err()
        );
        {
            let mut state = svc.state.lock().unwrap();
            state.observations.remove(&permit.observation_id);
            state.desktop.permits.remove(&permit.observation_id);
            assert!(
                state
                    .desktop
                    .check(&guard.binding, guard.frame_ref.as_ref(), expiry + 1)
                    .is_err()
            );
            state
                .desktop
                .check(&guard.binding, guard.pending_frame(), expiry + 1)
                .unwrap();
        }
        for point in [
            CollaborationBindingCheckpoint::ApprovalResume,
            CollaborationBindingCheckpoint::ToolDispatch,
            CollaborationBindingCheckpoint::ModelEgress,
            CollaborationBindingCheckpoint::FinalDelivery,
        ] {
            svc.verify_checkpoint(point, &guard.binding, "regular-1", guard.pending_frame())
                .unwrap();
        }
        let resumed = svc
            .admit_desktop(
                &db,
                &connections,
                &owner,
                "dev-1",
                &root,
                &DesktopInput {
                    frame_ref_id: None,
                    ..input
                },
                "resume",
                false,
            )
            .await
            .unwrap();
        let check = || {
            svc.verify_checkpoint(
                CollaborationBindingCheckpoint::ModelEgress,
                &resumed.binding,
                "resume",
                None,
            )
        };
        assert!(check().is_ok());
        use desk_agent_protocol::desktop_assistance::{
            DesktopControlAction, DesktopControlRequest,
        };
        let mut control = DesktopControlRequest {
            device_id: "dev-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            conversation_id: "regular".into(),
            action: DesktopControlAction::EmergencyStop,
            execution_scope: CollaborationExecutionScope::Executable,
            expected_mode_revision: 0,
            expected_control_revision: 0,
        };
        let stopped = svc
            .control(&db, &connections, &owner, control.clone())
            .await
            .unwrap();
        assert!(stopped.paused);
        assert_eq!(stopped.control_revision, 1);
        assert!(check().is_err());
        control.action = DesktopControlAction::Resume;
        assert!(
            svc.control(&db, &connections, &owner, control.clone())
                .await
                .is_err()
        );
        control.expected_control_revision = 1;
        let current = svc
            .control(&db, &connections, &owner, control)
            .await
            .unwrap();
        assert_eq!(current.control_revision, 2);
        assert!(!current.paused);
        assert!(check().is_err());
        let action = desk_agent_protocol::desktop_assistance::DesktopActionBinding {
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            conversation_id: root.clone(),
            mode_revision: 0,
            control_revision: 2,
        };
        assert!(svc.valid_action("dev-1", &action));
        let mut revoke = DesktopObservationStateChangedPayload {
            controller_connection_id: Some("ctrl-1".into()),
            connection_epoch: Some("ep-1".into()),
            reason: DesktopObservationRevokeReason::VideoSourceChanged,
            ai_agent_revision: 1,
            computer_use_revision: 1,
            revocation_generation: 3,
        };
        assert_eq!(svc.revoke_from_device("dev-1", &revoke).len(), 1);
        revoke.reason = DesktopObservationRevokeReason::SessionClosed;
        revoke.revocation_generation = 2;
        assert!(svc.revoke_from_device("dev-1", &revoke).is_empty());
        assert!(svc.valid_action("dev-1", &action));
        revoke.revocation_generation = 4;
        assert_eq!(svc.revoke_from_device("dev-1", &revoke).len(), 1);
        assert!(!svc.valid_action("dev-1", &action));
        svc.revoke_for_controller_connection("ctrl-1");
        assert!(check().is_err());
    }

    // 1. init_collaboration_session
    let init = svc
        .init_collaboration_session(
            &db,
            &connections,
            &owner,
            InitCollaborationSessionRequest {
                device_id: "dev-1".into(),
                controller_connection_id: "ctrl-1".into(),
                connection_epoch: "ep-1".into(),
                execution_scope: CollaborationExecutionScope::Executable,
                approval_mode: None,
                client_conversation_id: Some("e2e-1".into()),
                confirmed_no_review_id: Some("nr-1".into()),
            },
        )
        .await
        .unwrap();
    let root = init.root_conversation_id.clone();
    assert!(is_reserved_collaboration_key(&root));

    // 2. start observation (attaches to live collaboration root)
    let obs = svc
        .start(
            &owner,
            &connections,
            &model_cfg,
            StartDesktopAssistanceRequest {
                device_id: "dev-1".into(),
                controller_connection_id: "ctrl-1".into(),
                connection_epoch: "ep-1".into(),
                mode: DesktopAssistanceMode::ContinuousObserve,
                prompt: "打开计算器".into(),
                input_version: 1,
                utterance_id: None,
            },
        )
        .await
        .unwrap();

    // 3. submit_frame stores bounded ephemeral frame ref
    let jpeg = minimal_jpeg(640, 360);
    let validated = validate_jpeg_bytes(&jpeg).unwrap();
    let region = DesktopAssistanceFocusRegion {
        x: 100,
        y: 200,
        width: 300,
        height: 400,
    };
    let frame_resp = svc
        .submit_frame(
            &owner,
            &connections,
            &model_cfg,
            &speech_cfg,
            SubmitDesktopAssistanceFrameRequest {
                observation_id: obs.observation_id.clone(),
                controller_connection_id: "ctrl-1".into(),
                connection_epoch: "ep-1".into(),
                frame_seq: 1,
                input_version: 1,
                trigger: DesktopAssistanceTrigger::Initial,
                request_id: "collab-req-1".into(),
                input_kind: CollaborationInputKind::OwnerNewRequest,
                prompt_override: Some("打开计算器".into()),
                utterance_id: None,
                user_focus_region: Some(region),
                width: 640,
                height: 360,
                include_annotations: false,
            },
            validated,
        )
        .await
        .unwrap();
    responder.await.unwrap();
    assert_eq!(
        frame_resp.root_conversation_id.as_deref(),
        Some(root.as_str())
    );

    // 4. H-R1 rejects `collaboration: None` against reserved root key & DB root.
    let ordinary_ask = AiAgentAsk {
        conversation_id: Some(root.clone()),
        question: "bypass".into(),
        ..Default::default()
    };
    assert!(
        crate::ai_agent_orchestrator::owner_submission_conversation(
            &owner,
            "dev-1",
            &ordinary_ask,
            "ord-1",
        )
        .is_err()
    );
    assert!(
        crate::ai_agent_orchestrator::check_collaboration_root_access(&db, &root, false)
            .await
            .is_err()
    );

    // 5. Collaboration AskAiAgent atomically claims ephemeral frame once.
    let collab_ask = AiAgentAsk {
        conversation_id: Some(root.clone()),
        question: "打开计算器".into(),
        client_message_id: "msg-e2e-1".into(),
        ..Default::default()
    };
    let ctx = CollaborationAskContext {
        observation_id: obs.observation_id.clone(),
        request_id: "collab-req-1".into(),
        input_kind: CollaborationInputKind::OwnerNewRequest,
        mode_revision: init.mode_revision,
        frame_ref_id: Some(frame_resp.frame_ref.frame_ref_id.clone()),
        user_focus_region: Some(region),
    };
    let guard = svc
        .admit_collaboration_ask(&owner, "dev-1", "ctrl-1", &collab_ask, &ctx, true)
        .unwrap();
    assert!(guard.has_ephemeral_frame());
    assert!(guard.ephemeral_image_data_url().is_some());

    // Second claim fails closed (NEVER silently downgrades to text-only).
    let second_claim =
        svc.admit_collaboration_ask(&owner, "dev-1", "ctrl-1", &collab_ask, &ctx, true);
    assert!(second_claim.is_err());

    // Transient frame projection injects image + focus region into request copy only.
    let dest = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
        connection_id: "conn-1".into(),
        connection_revision: 1,
        model_id: "vision-m".into(),
        profile_revision: 1,
    };
    let persisted_msg = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "msg-e2e-1".into(),
        "打开计算器".into(),
        dest,
    )
    .unwrap();
    let mut outbound = desk_diagnose_core::seam::ModelRequest::text_only(
        vec![persisted_msg.clone()],
        desk_diagnose_core::prompt::ResponseFormatSpec::None,
    );
    outbound.context_conversation_id = Some(root.clone());
    outbound.agent_data = Some(Box::new(
        desk_diagnose_core::ai_agent::seam::AgentModelDataManifest {
            actor_id: "1".into(),
            conversation_id: root.clone(),
            source_device_ref: "dev-1".into(),
            request_memory_device_refs: Vec::new(),
            session_version: 1,
            lease_token: 1,
            input_revision: 1,
            actor_input_seq: 1,
            retrieval_episode_id: "ep-1".into(),
            task_id: None,
            policy_revision: 1,
            memory_state_generation: 0,
            control_generation: 0,
            selected_envelopes: vec![desk_diagnose_core::ai_agent::seam::SelectedAgentEnvelope {
                envelope_id: persisted_msg
                    .data_envelope
                    .as_ref()
                    .unwrap()
                    .envelope_id
                    .clone(),
            }],
            read_projection_ids: Vec::new(),
            current_memories: Vec::new(),
        },
    ));
    let mut with_attachment = outbound.clone();
    with_attachment.messages[0].set_image(Some("data:image/jpeg;base64,b3duZXI=".into()));
    guard.project_model_request(&mut with_attachment).unwrap();
    assert_eq!(with_attachment.messages[0].image_data_urls.len(), 2);
    assert_eq!(
        with_attachment.messages[0].image_data_urls[0],
        "data:image/jpeg;base64,b3duZXI="
    );
    let mut missing = outbound.clone();
    missing.messages.clear();
    assert!(guard.project_model_request(&mut missing).is_err());
    guard.project_model_request(&mut outbound).unwrap();
    assert!(persisted_msg.image_data_urls.is_empty());
    assert_eq!(outbound.messages[0].image_data_urls.len(), 1);
    assert!(outbound.messages[0].text.contains("x=100"));
    assert!(
        outbound.messages[0]
            .data_envelope
            .as_ref()
            .unwrap()
            .retention
            .delete_with_run
    );
    assert_eq!(
        outbound
            .agent_data
            .as_ref()
            .unwrap()
            .selected_envelopes
            .iter()
            .map(|e| e.envelope_id.as_str())
            .collect::<Vec<_>>(),
        vec!["user-message-images-msg-e2e-1"]
    );

    // 6. IMAGE_INPUT preflight requirement merges cleanly.
    use desk_diagnose_core::model_capability::{ModelCapabilities, ModelRequirements};
    let req = crate::model_dial::merge_collaboration_image_requirement(
        ModelRequirements::TEXT_ONLY,
        guard.has_ephemeral_frame(),
    );
    assert!(req.image_input);
    assert!(!ModelCapabilities { image_input: false }.satisfies(req));
    assert!(ModelCapabilities { image_input: true }.satisfies(req));

    // 7. Tool scope: ExplainOnly strips writes; both scopes strip indirect delegation.
    let mut exec_tools = desk_diagnose_core::read_tools::read_tool_registry();
    exec_tools.extend(desk_diagnose_core::subagent::tools::registry());
    exec_tools.extend(desk_diagnose_core::schedule::proposal::registry());
    filter_tools_for_collaboration_scope(CollaborationExecutionScope::Executable, &mut exec_tools);
    strip_indirect_delegation_tools(&mut exec_tools);
    assert!(
        !exec_tools
            .iter()
            .any(|t| t.name().starts_with("subagent_") || t.name().starts_with("schedule_"))
    );

    let mut explain_tools = desk_diagnose_core::read_tools::read_tool_registry();
    filter_tools_for_collaboration_scope(
        CollaborationExecutionScope::ExplainOnly,
        &mut explain_tools,
    );
    assert!(
        explain_tools
            .iter()
            .all(|t| t.effect == desk_diagnose_core::registry::ToolEffect::ReadOnly)
    );

    // 8. StreamingProseFilter strips `desktop_assist_meta` and `<secret:...>`.
    let mut filter = StreamingProseFilter::new();
    let mut partial = AiAgentEvent::partial("r1", 1, "OK <secret:tok1> done.");
    assert!(apply_streaming_prose_filter(&mut partial, &mut filter));
    assert!(!partial.partial_summary.unwrap().contains("tok1"));
    let mut meta_only = AiAgentEvent::partial(
        "r1",
        2,
        "```desktop_assist_meta\n{\"annotations\":[]}\n```\n",
    );
    assert!(!apply_streaming_prose_filter(&mut meta_only, &mut filter));
    let mut answer = AiAgentEvent::answer(
        "r1",
        3,
        "已打开计算器 <secret:pw>\n```desktop_assist_meta\n{\"annotations\":[]}\n```",
    );
    assert!(apply_streaming_prose_filter(&mut answer, &mut filter));
    let clean_answer = answer.answer.unwrap();
    assert!(clean_answer.contains("已打开计算器"));
    assert!(!clean_answer.contains("pw"));
    assert!(!clean_answer.contains("desktop_assist_meta"));

    // 9. Restart fail-closed invalidation: fresh service lacks in-memory binding.
    let restarted = OssDesktopAssistanceService::default();
    let restart_err = restarted
        .admit_collaboration_ask(&owner, "dev-1", "ctrl-1", &collab_ask, &ctx, false)
        .unwrap_err();
    assert!(matches!(
        restart_err,
        DesktopAssistanceError::Coded(DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED, _)
    ));
}

#[test]
fn derive_collaboration_conversation_key_reuses_matching_prefix_and_rejects_mismatch() {
    let key = derive_collaboration_conversation_key("1", "dev-1", Some("s1")).unwrap();
    assert_eq!(key, "collab:1:dev-1:s1");

    // Reusing the returned full key must NOT double-prefix.
    let reused = derive_collaboration_conversation_key("1", "dev-1", Some(&key)).unwrap();
    assert_eq!(reused, "collab:1:dev-1:s1");

    // Different owner or device must be rejected with PERMISSION_ERROR.
    let wrong_owner =
        derive_collaboration_conversation_key("1", "dev-1", Some("collab:2:dev-1:s1")).unwrap_err();
    assert!(matches!(
        wrong_owner,
        DesktopAssistanceError::Coded(DeskErrorCode::PERMISSION_ERROR, _)
    ));
    let wrong_device =
        derive_collaboration_conversation_key("1", "dev-1", Some("collab:1:dev-2:s1")).unwrap_err();
    assert!(matches!(
        wrong_device,
        DesktopAssistanceError::Coded(DeskErrorCode::PERMISSION_ERROR, _)
    ));

    // Empty suffix or nested prefix must be rejected.
    assert!(matches!(
        derive_collaboration_conversation_key("1", "dev-1", Some("collab:1:dev-1:")).unwrap_err(),
        DesktopAssistanceError::Coded(DeskErrorCode::INVALID_PARAMS, _)
    ));
    assert!(matches!(
        derive_collaboration_conversation_key(
            "1",
            "dev-1",
            Some("collab:1:dev-1:collab:1:dev-1:x")
        )
        .unwrap_err(),
        DesktopAssistanceError::Coded(DeskErrorCode::INVALID_PARAMS, _)
    ));
}

#[tokio::test]
async fn collaboration_approval_preference_persists_validates_and_rebinds_without_double_prefix() {
    use desk_diagnose_core::agent_approval_mode::AgentApprovalPreference;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let db = setup_db().await;
    let owner = SINGLE_ACCOUNT_USER_ID.to_string();
    let now = jiff::Timestamp::now();
    let now_rfc = desk_utils::datetime::rfc3339(now);

    let root = derive_collaboration_conversation_key(&owner, "dev-1", Some("pref-1")).unwrap();

    // Missing or invalid confirmation id for NoReview, or unsupported Manual mode, is rejected.
    for (mode, conf) in [
        (Some(AgentApprovalMode::NoReview), None),
        (Some(AgentApprovalMode::NoReview), Some("bad_id".into())),
        (None, Some("   ".into())),
        (Some(AgentApprovalMode::Manual), None),
    ] {
        let err = collaboration::persist_init_collaboration_session(
            &db,
            &owner,
            &InitCollaborationSessionRequest {
                device_id: "dev-1".into(),
                controller_connection_id: "ctrl-1".into(),
                connection_epoch: "ep-1".into(),
                execution_scope: CollaborationExecutionScope::Executable,
                approval_mode: mode,
                client_conversation_id: Some("pref-1".into()),
                confirmed_no_review_id: conf,
            },
            &root,
            &now_rfc,
            desk_agent_data_store::datetime::utc_now(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            DesktopAssistanceError::Coded(DeskErrorCode::INVALID_PARAMS, _)
        ));
    }

    // approval_mode: None + confirmed_no_review_id: Some(_) treated as NoReview.
    let init_resp = collaboration::persist_init_collaboration_session(
        &db,
        &owner,
        &InitCollaborationSessionRequest {
            device_id: "dev-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            approval_mode: None,
            client_conversation_id: Some("pref-1".into()),
            confirmed_no_review_id: Some("conf-1".into()),
        },
        &root,
        &now_rfc,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();
    assert_eq!(init_resp.start_generation, 1);

    let load_row = || async {
        crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq(&root))
            .one(&db)
            .await
            .unwrap()
            .unwrap()
    };

    let row1 = load_row().await;
    let pref1 = AgentApprovalPreference::decode(row1.approval_preference_json.as_deref()).unwrap();
    assert_eq!(pref1.mode, AgentApprovalMode::NoReview);
    assert_eq!(pref1.revision, 2);
    assert_eq!(pref1.no_review_confirmation_id.as_deref(), Some("conf-1"));
    assert!(
        desk_agent_protocol::capability_grant::NoReviewGrantProvenance {
            root_conversation_id: root.clone(),
            mode_revision: pref1.revision,
            confirmation_id: "conf-1".into(),
            decision_event_id: "ev-1".into(),
        }
        .validate()
        .is_ok()
    );

    // Updating scope to Manual is rejected with INVALID_PARAMS.
    let manual_err = collaboration::persist_update_collaboration_scope(
        &db,
        &owner,
        &UpdateCollaborationScopeRequest {
            root_conversation_id: root.clone(),
            device_id: "dev-1".into(),
            expected_mode_revision: init_resp.mode_revision,
            execution_scope: CollaborationExecutionScope::Executable,
            approval_mode: Some(AgentApprovalMode::Manual),
            confirmed_no_review_id: None,
        },
        &now_rfc,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        manual_err,
        DesktopAssistanceError::Coded(DeskErrorCode::INVALID_PARAMS, _)
    ));

    // Updating scope to AiReview clears no_review_confirmation_id and increments version.
    let upd1 = collaboration::persist_update_collaboration_scope(
        &db,
        &owner,
        &UpdateCollaborationScopeRequest {
            root_conversation_id: root.clone(),
            device_id: "dev-1".into(),
            expected_mode_revision: init_resp.mode_revision,
            execution_scope: CollaborationExecutionScope::ExplainOnly,
            approval_mode: Some(AgentApprovalMode::AiReview),
            confirmed_no_review_id: Some("should-clear".into()),
        },
        &now_rfc,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();
    let row2 = load_row().await;
    assert_eq!(row2.version, row1.version + 1);
    let pref2 = AgentApprovalPreference::decode(row2.approval_preference_json.as_deref()).unwrap();
    assert_eq!(pref2.mode, AgentApprovalMode::AiReview);
    assert_eq!(pref2.revision, 3);
    assert_eq!(pref2.no_review_confirmation_id, None);
    let sess2 = PersistedAgentSession::decode_boxed_json(&row2.state_json).unwrap();
    assert_eq!(
        sess2.collaboration_root.unwrap().confirmed_no_review_id,
        None
    );

    // Updating scope with approval_mode: None, confirmed_no_review_id: None preserves AiReview.
    let upd2 = collaboration::persist_update_collaboration_scope(
        &db,
        &owner,
        &UpdateCollaborationScopeRequest {
            root_conversation_id: root.clone(),
            device_id: "dev-1".into(),
            expected_mode_revision: upd1.mode_revision,
            execution_scope: CollaborationExecutionScope::Executable,
            approval_mode: None,
            confirmed_no_review_id: None,
        },
        &now_rfc,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();
    let row3 = load_row().await;
    assert_eq!(row3.version, row2.version + 1);
    let pref3 = AgentApprovalPreference::decode(row3.approval_preference_json.as_deref()).unwrap();
    assert_eq!(pref3.mode, AgentApprovalMode::AiReview);
    assert_eq!(pref3.revision, 3);

    // Re-init with NoReview increments start_generation and binds new confirmation.
    let reinit = collaboration::persist_init_collaboration_session(
        &db,
        &owner,
        &InitCollaborationSessionRequest {
            device_id: "dev-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            approval_mode: Some(AgentApprovalMode::NoReview),
            client_conversation_id: Some(root.clone()),
            confirmed_no_review_id: Some("conf-2".into()),
        },
        &root,
        &now_rfc,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();
    assert_eq!(reinit.start_generation, 2);
    assert_eq!(reinit.mode_revision, upd2.mode_revision + 1);
    let row4 = load_row().await;
    assert_eq!(row4.version, row3.version + 1);
    let pref4 = AgentApprovalPreference::decode(row4.approval_preference_json.as_deref()).unwrap();
    assert_eq!(pref4.mode, AgentApprovalMode::NoReview);
    assert_eq!(pref4.revision, 4);
    assert_eq!(pref4.no_review_confirmation_id.as_deref(), Some("conf-2"));

    // Re-init with the SAME (NoReview, "conf-2") is idempotent and does NOT bump approval_preference.revision.
    let reinit_same = collaboration::persist_init_collaboration_session(
        &db,
        &owner,
        &InitCollaborationSessionRequest {
            device_id: "dev-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            approval_mode: Some(AgentApprovalMode::NoReview),
            client_conversation_id: Some(root.clone()),
            confirmed_no_review_id: Some("conf-2".into()),
        },
        &root,
        &now_rfc,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();
    assert_eq!(reinit_same.start_generation, 3);
    let row4_same = load_row().await;
    let pref4_same =
        AgentApprovalPreference::decode(row4_same.approval_preference_json.as_deref()).unwrap();
    assert_eq!(pref4_same.mode, AgentApprovalMode::NoReview);
    assert_eq!(pref4_same.revision, 4);
    assert_eq!(
        pref4_same.no_review_confirmation_id.as_deref(),
        Some("conf-2")
    );

    // Re-init without approval_mode invalidates stale NoReview confirmation (resets to AiReview).
    let reinit2 = collaboration::persist_init_collaboration_session(
        &db,
        &owner,
        &InitCollaborationSessionRequest {
            device_id: "dev-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            approval_mode: None,
            client_conversation_id: Some(root.clone()),
            confirmed_no_review_id: None,
        },
        &root,
        &now_rfc,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();
    assert_eq!(reinit2.start_generation, 4);
    let row5 = load_row().await;
    let pref5 = AgentApprovalPreference::decode(row5.approval_preference_json.as_deref()).unwrap();
    assert_eq!(pref5.mode, AgentApprovalMode::AiReview);
    assert_eq!(pref5.revision, 5);
    assert_eq!(pref5.no_review_confirmation_id, None);
    let sess5 = PersistedAgentSession::decode_boxed_json(&row5.state_json).unwrap();
    assert_eq!(
        sess5.collaboration_root.unwrap().confirmed_no_review_id,
        None
    );

    // Ordinary save_preference() still rejects collaboration roots (H-R1).
    let ordinary_err = crate::agent_approval_store::save_preference(
        &db,
        &owner,
        UpdateAgentApprovalMode {
            session: root.clone(),
            expected_revision: pref5.revision,
            mode: AgentApprovalMode::NoReview,
            no_review_confirmation_id: Some("conf-bypass".into()),
        },
    )
    .await
    .unwrap_err();
    assert!(ordinary_err.to_string().contains("collaboration"));
}

#[test]
fn stop_revokes_observation_wipes_frames_and_invalidates_all_turn_checkpoints() {
    let svc = OssDesktopAssistanceService::default();
    let owner = SINGLE_ACCOUNT_USER_ID.to_string();
    let root = "collab:1:dev-1:stop-check";
    insert_test_obs(&svc, "obs-stop", "dev-1", Some(root));
    insert_test_live_collab(
        &svc,
        root,
        "obs-stop",
        CollaborationExecutionScope::Executable,
    );
    let binding = svc
        .require_live_binding(root)
        .unwrap()
        .binding("req-stop")
        .unwrap();
    let now_ms = now_unix_ms();
    let frame_ref = EphemeralCollaborationFrameRef {
        frame_ref_id: "ef-stop".into(),
        observation_id: "obs-stop".into(),
        frame_seq: 1,
        width: 640,
        height: 360,
        video_source_key: Some("display-0".into()),
        expires_at_unix_ms: now_ms + 30_000,
        request_id: "req-stop".into(),
    };
    svc.state
        .lock()
        .unwrap()
        .ephemeral_frames
        .insert(
            EphemeralFrameEntry {
                frame_ref: frame_ref.clone(),
                owner_user_id: owner.clone(),
                mode_revision: 1,
                review_status: FrameReviewStatus::Approved,
                claimed: false,
                bytes: vec![0xFF, 0xD8, 0xFF, 0xD9],
                data_url: "data:image/jpeg;base64,/9j/2Q==".into(),
            },
            now_ms,
        )
        .unwrap();

    let stopped = svc
        .stop(
            &owner,
            &StopDesktopAssistanceRequest {
                observation_id: "obs-stop".into(),
                reason: None,
            },
        )
        .unwrap();
    assert_eq!(stopped.status, DesktopAssistanceStatus::Stopped);
    assert!(
        !svc.state
            .lock()
            .unwrap()
            .ephemeral_frames
            .contains_bytes("req-stop")
    );
    assert!(
        svc.require_live_binding(root)
            .unwrap()
            .observation_id
            .is_none()
    );

    // Every checkpoint must fail immediately both with and without frame_ref.
    for cp in [
        CollaborationBindingCheckpoint::ModelEgress,
        CollaborationBindingCheckpoint::ToolDispatch,
        CollaborationBindingCheckpoint::ApprovalResume,
        CollaborationBindingCheckpoint::FinalDelivery,
    ] {
        assert!(matches!(
            svc.verify_checkpoint(cp, &binding, "req-stop", Some(&frame_ref))
                .unwrap_err(),
            DesktopAssistanceError::Coded(DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED, _)
        ));
        assert!(matches!(
            svc.verify_checkpoint(cp, &binding, "req-stop", None)
                .unwrap_err(),
            DesktopAssistanceError::Coded(DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED, _)
        ));
    }
}

#[test]
fn extend_active_window_extends_only_active_unexpired_observations_to_five_minutes() {
    assert_eq!(DEFAULT_MAX_DURATION_SECS, 300);
    let now = now_unix_ms();
    let mut obs = ActiveObservation {
        observation_id: "obs-ext".into(),
        owner_user_id: "1".into(),
        device_id: "dev-1".into(),
        root_conversation_id: Some("root-ext".into()),
        controller_connection_id: "ctrl-1".into(),
        connection_epoch: "ep-1".into(),
        source_generation: 1,
        mode: DesktopAssistanceMode::ContinuousObserve,
        prompt: "watch".into(),
        input_version: 1,
        frame_seq: 0,
        remaining_images: 10,
        expires_at_unix_ms: now + 10_000,
        lease_expires_at_unix_ms: now + 10_000,
        last_frame_at_unix_ms: None,
        status: DesktopAssistanceStatus::Active,
        video_source_key: Some("src-1".into()),
        approved_answers: HashMap::new(),
        last_answer_id: None,
        last_answer_text: None,
        last_answer_replays: 0,
        play_generation: 0,
        active_tts_cancel: None,
        active_playback_id: None,
        playback_revoked: false,
        active_asr_cancels: Vec::new(),
        playback_intervals: Vec::new(),
    };
    obs.extend_active_window(now);
    assert_eq!(
        obs.expires_at_unix_ms,
        now + i64::from(DEFAULT_MAX_DURATION_SECS) * 1000
    );
    assert_eq!(
        obs.lease_expires_at_unix_ms,
        now + i64::from(DEFAULT_LEASE_TTL_SECS) * 1000
    );

    // Stopped observations are never extended.
    let stopped_exp = obs.expires_at_unix_ms;
    obs.status = DesktopAssistanceStatus::Stopped;
    obs.extend_active_window(now + 60_000);
    assert_eq!(obs.expires_at_unix_ms, stopped_exp);

    // Expired observations are never revived.
    obs.status = DesktopAssistanceStatus::Active;
    obs.expires_at_unix_ms = now - 1;
    obs.lease_expires_at_unix_ms = now - 1;
    obs.extend_active_window(now);
    assert_eq!(obs.expires_at_unix_ms, now - 1);
}

#[tokio::test]
async fn fresh_no_review_collaboration_root_proposal_and_provenance_validate() {
    use desk_agent_protocol::ai_agent::approval_mode::AgentApprovalMode;
    use desk_agent_protocol::capability_grant::NoReviewGrantProvenance;
    use desk_agent_protocol::desktop_assistance::{
        CollaborationExecutionScope, InitCollaborationSessionRequest,
    };
    use desk_diagnose_core::agent_approval_mode::AgentApprovalPreference;
    use desk_diagnose_core::dynamic_run::{
        AgentRunEvent, AgentRunEventKind, GrantRequestItem, PermissionRequest,
        PermissionRequestState, PermissionRequestedEvent,
    };
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let db = setup_db().await;
    let owner = SINGLE_ACCOUNT_USER_ID.to_string();
    let root = derive_collaboration_conversation_key(&owner, "dev-1", Some("fresh-nr")).unwrap();
    let now_rfc = desk_utils::datetime::rfc3339(jiff::Timestamp::now());
    collaboration::persist_init_collaboration_session(
        &db,
        &owner,
        &InitCollaborationSessionRequest {
            device_id: "dev-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            approval_mode: Some(AgentApprovalMode::NoReview),
            client_conversation_id: Some("fresh-nr".into()),
            confirmed_no_review_id: Some("nr-fresh-1".into()),
        },
        &root,
        &now_rfc,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();

    let row = crate::entity::agent_session::Entity::find()
        .filter(crate::entity::agent_session::Column::ConversationId.eq(&root))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let pref = AgentApprovalPreference::decode(row.approval_preference_json.as_deref()).unwrap();
    assert_eq!(pref.mode, AgentApprovalMode::NoReview);
    assert!(pref.revision > 1);

    let event = PermissionRequestedEvent {
        event: AgentRunEvent {
            schema_version: 2,
            event_id: "ev-req-1".into(),
            run_id: root.clone(),
            event_seq: 2,
            input_revision: 1,
            kind: AgentRunEventKind::PermissionRequested,
            correlation_id: Some("rq-1".into()),
            source_envelope_ids: vec![],
            result_envelope_ids: vec![],
            created_at: now_rfc.clone(),
        },
        request: PermissionRequest {
            schema_version: 3,
            request_id: "rq-1".into(),
            input_revision: 1,
            state: PermissionRequestState::Pending,
            items: vec![GrantRequestItem {
                item_id: "call-1".into(),
                provider_id: "desktop.session".into(),
                tool_name: "desktop_inspect_session".into(),
                expected_effect:
                    desk_agent_protocol::capability_provider::CapabilityEffect::ReadDevice,
                resource_scope: vec!["target:current_device".into()],
                operation_scope: vec!["observe".into()],
                export_destinations: vec![],
                canonical_input_json: None,
                canonical_input_digest_sha256: None,
                command_confirmation: None,
                selected_device_target: None,
                launch_confirmation: None,
                skill_materialize_confirmation: None,
                suggested_max_uses: 16,
                reason: "inspect".into(),
            }],
            created_at: now_rfc,
            input_source: None,
            group: None,
        },
        approval_mode_revision: Some(pref.revision),
    };
    event.validate().unwrap();
    NoReviewGrantProvenance {
        root_conversation_id: root,
        mode_revision: pref.revision,
        confirmation_id: "nr-fresh-1".into(),
        decision_event_id: "ev-dec-1".into(),
    }
    .validate()
    .unwrap();
}

#[tokio::test]
async fn stale_owner_no_review_grant_is_skipped_by_find_candidate_and_filter() {
    use desk_agent_protocol::ai_agent::approval_mode::AgentApprovalMode;
    use desk_agent_protocol::capability_grant::{
        CAPABILITY_GRANT_SCHEMA_VERSION, CapabilityGrant, CapabilityGrantIssuer,
        CapabilityGrantLimits, CapabilityGrantUsePolicy, CapabilityRiskTier,
        NoReviewGrantProvenance,
    };
    use desk_agent_protocol::capability_provider::{CapabilityEffect, ProductSurface};
    use desk_diagnose_core::capability_grant::CapabilityGrantCall;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};

    let db = setup_db().await;
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID.to_string();
    let now_rfc = desk_agent_data_store::datetime::utc_now().to_rfc3339();
    let root =
        collaboration::derive_collaboration_conversation_key(&owner, "dev-1", Some("stale-nr"))
            .unwrap();

    collaboration::persist_init_collaboration_session(
        &db,
        &owner,
        &InitCollaborationSessionRequest {
            device_id: "dev-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            approval_mode: Some(AgentApprovalMode::NoReview),
            client_conversation_id: Some("stale-nr".into()),
            confirmed_no_review_id: Some("nr-stale-1".into()),
        },
        &root,
        &now_rfc,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();

    let grant = CapabilityGrant {
        schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
        grant_id: "grant-stale-nr-1".into(),
        actor_id: owner.clone(),
        run_id: root.clone(),
        input_revision: 1,
        surface: ProductSurface::OssPersonalOwner,
        target_device_id: "dev-1".into(),
        target_session_id: None,
        provider_id: "desktop.ui".into(),
        capability_id: "desktop.inspect.ui".into(),
        tool_name: "desktop_inspect_ui".into(),
        tool_schema_version: 1,
        effect: CapabilityEffect::ReadDevice,
        risk_tier: CapabilityRiskTier::R1,
        resource_scope: vec!["target:current_device".into()],
        operation_scope: vec!["observe".into()],
        export_destinations: vec![],
        allowed_envelope_ids: vec![],
        use_policy: CapabilityGrantUsePolicy::Reusable,
        canonical_input_digest_sha256: None,
        issued_by: CapabilityGrantIssuer::OwnerNoReview(NoReviewGrantProvenance {
            root_conversation_id: root.clone(),
            mode_revision: 2,
            confirmation_id: "nr-stale-1".into(),
            decision_event_id: "ev-dec-missing".into(),
        }),
        issued_at_unix_ms: 1_000,
        remaining_uses: 10,
        limits: CapabilityGrantLimits {
            max_bytes_per_call: 262_144,
            max_items_per_call: 4096,
            max_calls: 16,
        },
        policy_revision: 1,
        readiness_revision: 1,
        revoked_at_unix_ms: None,
        revoked_reason: None,
    };

    // Advance session approval revision to 3 so the revision-2 OwnerNoReview grant is stale.
    crate::entity::agent_session::Entity::update_many()
        .col_expr(
            crate::entity::agent_session::Column::ApprovalPreferenceJson,
            Expr::value(
                r#"{"mode":"no_review","revision":3,"no_review_confirmation_id":"nr-stale-1"}"#,
            ),
        )
        .filter(crate::entity::agent_session::Column::ConversationId.eq(&root))
        .exec(&db)
        .await
        .unwrap();

    let store = crate::capability_grant_store::SignalCapabilityGrantStore::new(db);
    let filtered = store
        .filter_live_ai_parents(&root, vec![grant.clone()], 2_000)
        .await
        .unwrap();
    assert!(
        filtered.is_empty(),
        "stale OwnerNoReview grant must be filtered out"
    );

    let call = CapabilityGrantCall {
        actor_id: &owner,
        run_id: &root,
        input_revision: 1,
        surface: ProductSurface::OssPersonalOwner,
        target_device_id: "dev-1",
        target_session_id: None,
        provider_id: "desktop.ui",
        capability_id: "desktop.inspect.ui",
        tool_name: "desktop_inspect_ui",
        tool_schema_version: 1,
        effect: CapabilityEffect::ReadDevice,
        risk_tier: CapabilityRiskTier::R1,
        resource_scope: &["target:current_device".into()],
        operation_scope: &["observe".into()],
        export_destinations: &[],
        envelope_ids: &[],
        canonical_input_digest_sha256: "",
        policy_revision: 1,
        readiness_revision: 1,
        byte_count: 1,
        item_count: 1,
        now_unix_ms: 2_000,
    };
    let grants = [grant];
    let candidate = store.find_candidate(&grants, &call).await.unwrap();
    assert!(
        candidate.is_none(),
        "stale OwnerNoReview grant must not be selected"
    );
}

#[test]
fn question_resume_requires_the_original_live_observation_and_strips_the_frame() {
    let svc = OssDesktopAssistanceService::default();
    let scope = CollaborationExecutionScope::ExplainOnly;
    let owner = SINGLE_ACCOUNT_USER_ID.to_string();
    let root = "root";
    insert_test_obs(&svc, "original", "dev-1", Some(root));
    insert_test_live_collab(&svc, root, "original", scope);
    let binding = svc
        .require_live_binding(root)
        .unwrap()
        .binding("first")
        .unwrap();
    let guard = CollaborationTurnGuard::new(
        desk_agent_protocol::desktop_assistance::CollaborationAskContext {
            observation_id: "original".into(),
            request_id: "first".into(),
            input_kind: CollaborationInputKind::OwnerFollowUp,
            mode_revision: 1,
            frame_ref_id: Some("first-frame".into()),
            user_focus_region: None,
        },
        binding,
        scope,
        None,
        Some("old".into()),
        "msg".into(),
        svc.delivery_control(),
        1,
    );
    svc.remember_turn("turn", &guard);
    let mut session = PersistedAgentSession::new(
        root,
        &owner,
        "dev-1",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-12-01T00:00:00Z",
    );
    session.collaboration_root = Some(desk_diagnose_core::session::CollaborationRootMeta {
        device_id: "dev-1".into(),
        execution_scope: scope,
        mode_revision: 1,
        start_generation: 1,
        confirmed_no_review_id: None,
    });
    let resume = || svc.resume_question(&session, "turn", "resume");
    let resumed = resume().unwrap();
    assert!(resumed.ctx.frame_ref_id.is_none() && resumed.ephemeral_image_data_url().is_none());
    assert_eq!(
        resumed.ctx.input_kind,
        CollaborationInputKind::OwnerFollowUp
    );
    assert_eq!(resumed.binding.request_id, "resume");
    for status in [
        DesktopAssistanceStatus::Stopped,
        DesktopAssistanceStatus::Revoked,
        DesktopAssistanceStatus::Expired,
    ] {
        svc.state
            .lock()
            .unwrap()
            .observations
            .get_mut("original")
            .unwrap()
            .status = status;
        assert!(resume().is_none());
    }
    for lease in [true, false] {
        insert_test_obs(&svc, "original", "dev-1", Some(root));
        {
            let mut state = svc.state.lock().unwrap();
            let obs = state.observations.get_mut("original").unwrap();
            if lease {
                obs.lease_expires_at_unix_ms = now_unix_ms() - 19_000;
            } else {
                obs.expires_at_unix_ms = now_unix_ms();
            }
        }
        assert!(resume().is_none());
    }
    insert_test_obs(&svc, "original", "dev-1", Some(root));
    insert_test_obs(&svc, "other", "dev-1", Some(root));
    insert_test_live_collab(&svc, root, "other", scope);
    assert!(resume().is_none());
}
