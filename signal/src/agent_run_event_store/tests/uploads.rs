use super::*;
use desk_agent_data_store::upload_store;
use desk_diagnose_core::conversation_attachment::{MAX_UPLOAD_BYTES, upload::PreparedUpload};
use desk_utils::error::DeskErrorCode;
use sea_orm::{ConnectionTrait, PaginatorTrait, QueryFilter};

#[tokio::test]
async fn first_message_eight_uploads_replay_rollback_queue_and_retention() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("uploads.sqlite");
    let db = file_db(&path).await;
    let store = SignalAgentRunEventStore::new(db.clone());
    let actor = owner_actor();

    // Stage 8 x 2 MiB files via upload_store.
    let big_content = vec![b'L'; MAX_UPLOAD_BYTES];
    let mut staged_ids = Vec::new();
    for i in 0..8 {
        let prepared = PreparedUpload {
            file_name: format!("part-{i}.log"),
            kind: desk_diagnose_core::conversation_attachment::ContentKind::Text,
            media_type: "text/plain".into(),
            content: big_content.clone(),
            size_bytes: MAX_UPLOAD_BYTES as u64,
            line_count: Some(1),
            width: None,
            height: None,
        };
        let row = upload_store::stage(&db, &actor, &prepared, 10_000 + i as i64)
            .await
            .unwrap();
        staged_ids.push(row.id);
    }

    // Native first-message admission attaches all 8 x 2 MiB atomically.
    let mut input = params("evt-8", "msg-8", "Inspect these 8 logs");
    input.upload_ids = staged_ids.clone();
    let ack = store.append_user_followup(&input).await.unwrap();
    assert!(ack.newly_appended);
    assert_eq!(
        crate::agent_attachment_store::usage(&db, &input.run_id, &actor)
            .await
            .unwrap(),
        (8 * MAX_UPLOAD_BYTES) as u64
    );
    assert_eq!(
        desk_agent_data_store::entity::agent_upload::Entity::find()
            .filter(desk_agent_data_store::entity::agent_upload::Column::OwnerUserId.eq(&actor))
            .count(&db)
            .await
            .unwrap(),
        0
    );

    // Replay with identical upload_ids succeeds; reordered/removed upload_ids conflict.
    let replay = store.append_user_followup(&input).await.unwrap();
    assert!(!replay.newly_appended);
    let mut reordered = input.clone();
    reordered.upload_ids.reverse();
    assert!(store.append_user_followup(&reordered).await.is_err());
    let mut empty_replay = input.clone();
    empty_replay.upload_ids.clear();
    assert!(store.append_user_followup(&empty_replay).await.is_err());

    // >8 upload_ids fails with AI_UPLOAD_TOO_LARGE (122).
    let mut too_many = params("evt-9", "msg-9", "too many");
    too_many.upload_ids = (0..9).map(|i| format!("id-{i}")).collect();
    let err = store.append_user_followup(&too_many).await.unwrap_err();
    assert_eq!(
        err.error_code,
        Some(DeskErrorCode::AI_UPLOAD_TOO_LARGE.code())
    );

    // Missing/consumed upload ID fails with AI_UPLOAD_UNAVAILABLE (125) and rolls back new session.
    let mut missing = params("evt-missing", "msg-missing", "missing upload");
    missing.run_id = "new-run-rollback".into();
    missing.upload_ids = vec![staged_ids[0].clone()];
    let err = store.append_user_followup(&missing).await.unwrap_err();
    assert_eq!(
        err.error_code,
        Some(DeskErrorCode::AI_UPLOAD_UNAVAILABLE.code())
    );
    assert!(
        agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq("new-run-rollback"))
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );

    // Simulated insert_in failure rolls back both session creation and take_entered deletion.
    let small = PreparedUpload {
        file_name: "rollback.log".into(),
        kind: desk_diagnose_core::conversation_attachment::ContentKind::Text,
        media_type: "text/plain".into(),
        content: b"rollback body\n".to_vec(),
        size_bytes: 14,
        line_count: Some(1),
        width: None,
        height: None,
    };
    let staged_rb = upload_store::stage(&db, &actor, &small, 20_000)
        .await
        .unwrap();
    db.execute_unprepared(&format!(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON agent_attachment WHEN NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
        staged_rb.id
    ))
    .await
    .unwrap();
    let mut rb_input = params("evt-rb", "msg-rb", "rollback test");
    rb_input.run_id = "run-rollback-trigger".into();
    rb_input.upload_ids = vec![staged_rb.id.clone()];
    assert!(store.append_user_followup(&rb_input).await.is_err());
    db.execute_unprepared("DROP TRIGGER fail_insert")
        .await
        .unwrap();
    assert!(
        agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq("run-rollback-trigger"))
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        desk_agent_data_store::entity::agent_upload::Entity::find_by_id(&staged_rb.id)
            .one(&db)
            .await
            .unwrap()
            .is_some()
    );

    // Queued enqueue_tracked idempotency + cancel_owner_request cleanup + queued activation.
    let q_staged_1 = upload_store::stage(&db, &actor, &small, 30_000)
        .await
        .unwrap();
    let mut q_input = params("evt-q1", "msg-q1", "queued with upload");
    q_input.run_id = "run-queued-uploads".into();
    q_input.read_context =
        Some(ReadContextSelection::capture(&[], &q_input.current_scope).unwrap());
    q_input.upload_ids = vec![q_staged_1.id.clone()];
    let ask_q = desk_agent_protocol::ai_agent::AiAgentAsk {
        question: q_input.message.text.clone(),
        client_message_id: q_input.message.message_id.clone(),
        client_timezone: q_input.client_timezone.clone(),
        conversation_id: q_input.client_conversation_id.clone(),
        upload_ids: q_input.upload_ids.clone(),
        ..Default::default()
    };
    let enqueue = || OwnerAdmission::Enqueue {
        ask: &ask_q,
        limit: 4,
        reply_connection_id: None,
    };
    let OwnerAdmissionResult::Queued { row: q1, .. } = store
        .admit_user_input(&q_input, None, enqueue())
        .await
        .unwrap()
    else {
        panic!("expected queued");
    };
    // Duplicate queued submission does not fail link_request.
    assert!(matches!(
        store
            .admit_user_input(&q_input, None, enqueue())
            .await
            .unwrap(),
        OwnerAdmissionResult::Queued { .. }
    ));

    // Activation consumes linked upload and inserts attachment.
    store
        .admit_user_input(
            &q_input,
            None,
            OwnerAdmission::Activate {
                issue_source: None,
                request_id: &q1.request_id,
            },
        )
        .await
        .unwrap()
        .native()
        .unwrap();
    assert!(
        desk_agent_data_store::entity::agent_upload::Entity::find_by_id(&q_staged_1.id)
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );

    // Cancel cleanup removes linked upload without touching other rows.
    let q_staged_cancel = upload_store::stage(&db, &actor, &small, 40_000)
        .await
        .unwrap();
    let mut c_input = params("evt-q2", "msg-q2", "cancel queued upload");
    c_input.run_id = "run-cancel-uploads".into();
    c_input.read_context = q_input.read_context.clone();
    c_input.upload_ids = vec![q_staged_cancel.id.clone()];
    let ask_c = desk_agent_protocol::ai_agent::AiAgentAsk {
        question: c_input.message.text.clone(),
        client_message_id: c_input.message.message_id.clone(),
        client_timezone: c_input.client_timezone.clone(),
        conversation_id: c_input.client_conversation_id.clone(),
        upload_ids: c_input.upload_ids.clone(),
        ..Default::default()
    };
    let OwnerAdmissionResult::Queued { row: q2, .. } = store
        .admit_user_input(
            &c_input,
            None,
            OwnerAdmission::Enqueue {
                ask: &ask_c,
                limit: 4,
                reply_connection_id: None,
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected queued cancel");
    };
    main_request::cancel_owner_request(&db, &actor, &c_input.run_id, &q2.request_id, 41_000)
        .await
        .unwrap();
    assert!(
        desk_agent_data_store::entity::agent_upload::Entity::find_by_id(&q_staged_cancel.id)
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );

    // Purge unbound expired upload via upload_store::purge_unbound_expired.
    let expired = upload_store::stage(&db, &actor, &small, 1_000)
        .await
        .unwrap();
    let fresh = upload_store::stage(&db, &actor, &small, 100_000_000_000)
        .await
        .unwrap();
    upload_store::purge_unbound_expired(
        &db,
        1_000 + desk_agent_data_store::secret_store::UNBOUND_RETENTION_MS + 60_000,
    )
    .await
    .unwrap();
    assert!(
        desk_agent_data_store::entity::agent_upload::Entity::find_by_id(&expired.id)
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        desk_agent_data_store::entity::agent_upload::Entity::find_by_id(&fresh.id)
            .one(&db)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn device_uploads_validate_client_key_register_file_scope_replay_and_reapprove_after_revoke()
{
    use desk_agent_protocol::{
        ai_agent::DeviceUploadInput,
        computer_use::{ObjectKind, ObjectRef, VerifiedSessionFile},
    };
    use desk_diagnose_core::file_scope::{DirectoryConsentSource, DirectoryConsentState};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("device-uploads.sqlite");
    let db = file_db(&path).await;
    let store = SignalAgentRunEventStore::new(db.clone());
    let actor = owner_actor();
    let device_id = "device-1";

    let verified = |file_name: &str, size_bytes: u64, snap: &str| {
        vec![
            crate::agent_run_event_store::device_uploads::VerifiedDeviceUploadDir {
                device_ref: device_id.into(),
                device_id: device_id.into(),
                canonical_path: "/home/user/Downloads/lcxbox-agent-sessions/client-devup-1".into(),
                directory: ObjectRef {
                    token: format!("tok-{snap}"),
                    snapshot_id: snap.into(),
                    object_kind: ObjectKind::Directory,
                    expires_at: String::new(),
                },
                files: vec![VerifiedSessionFile {
                    file_name: file_name.into(),
                    size_bytes,
                }],
            },
        ]
    };

    // Missing client_conversation_id is rejected (never falls back to run_id).
    let mut missing_key = params("evt-du-nokey", "msg-du-nokey", "inspect archive");
    missing_key.client_conversation_id = None;
    missing_key.device_upload_inputs = vec![DeviceUploadInput {
        device_ref: device_id.into(),
        file_name: "dump.tar.gz".into(),
    }];
    missing_key.verified_device_uploads = verified("dump.tar.gz", 42_000, "snap-0");
    let err = store.append_user_followup(&missing_key).await.unwrap_err();
    assert_eq!(err.error_code, Some(DeskErrorCode::INVALID_PARAMS.code()));

    // First turn adopts client metadata before file_scope_subject and approves directory.
    let mut first = params("evt-du-1", "msg-du-1", "inspect archive");
    first.run_id = "run-du-1".into();
    first.client_conversation_id = Some("client-devup-1".into());
    first.device_upload_inputs = vec![DeviceUploadInput {
        device_ref: device_id.into(),
        file_name: "dump.tar.gz".into(),
    }];
    first.verified_device_uploads = verified("dump.tar.gz", 42_000, "snap-1");
    let ack = store.append_user_followup(&first).await.unwrap();
    assert!(ack.newly_appended);

    let session_row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&first.run_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let session = PersistedAgentSession::decode_json(&session_row.state_json).unwrap();
    assert_eq!(session.device_uploads.len(), 1);
    assert_eq!(session.device_uploads[0].device_ref, device_id);
    assert_eq!(session.device_uploads[0].file_name, "dump.tar.gz");
    assert_eq!(session.device_uploads[0].size_bytes, 42_000);
    let first_req_id = session.device_uploads[0].directory_request_id.clone();
    assert_eq!(session.file_scope.records().len(), 1);
    assert_eq!(
        session.file_scope.records()[0].state,
        DirectoryConsentState::Approved
    );
    assert_eq!(
        session.file_scope.records()[0].proposal.source,
        DirectoryConsentSource::OwnerSelection
    );
    let ui_refs = serde_json::to_value(&session.ui_references).unwrap();
    assert!(ui_refs.to_string().contains(&first_req_id));

    // Identical replay succeeds; mismatched device_uploads conflicts.
    let replay = store.append_user_followup(&first).await.unwrap();
    assert!(!replay.newly_appended);
    let mut mismatch = first.clone();
    mismatch.device_upload_inputs = vec![DeviceUploadInput {
        device_ref: device_id.into(),
        file_name: "other.bin".into(),
    }];
    assert!(store.append_user_followup(&mismatch).await.is_err());

    // Revoking the approved directory and sending a new message appends a NEW
    // Approved record while preserving the old Revoked audit record.
    let session_store = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .with_client_metadata(Some("client-devup-1".into()), AgentSessionSurface::AiAgent);
    let subject = session
        .file_scope_subject(&actor, device_id, &first.run_id)
        .unwrap();
    session_store
        .update_file_scope(
            &desk_diagnose_core::file_scope::transaction::FileScopeUpdate {
                subject,
                client_conversation_id: "client-devup-1".into(),
                client_request_id: "revoke-du-1".into(),
                expected_revision: session.file_scope.revision(),
                mutation: desk_diagnose_core::file_scope::transaction::FileScopeMutation::Revoke {
                    directory_request_id: first_req_id.clone(),
                },
            },
            desk_agent_data_store::datetime::utc_now(),
        )
        .await
        .unwrap();

    let mut second = params("evt-du-2", "msg-du-2", "re-uploaded archive");
    second.run_id = "run-du-1".into();
    second.client_conversation_id = Some("client-devup-1".into());
    second.device_upload_inputs = vec![DeviceUploadInput {
        device_ref: device_id.into(),
        file_name: "dump2.tar.gz".into(),
    }];
    second.verified_device_uploads = verified("dump2.tar.gz", 84_000, "snap-2");
    let second_ack = store.append_user_followup(&second).await.unwrap();
    assert!(second_ack.newly_appended);

    let row_after = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&first.run_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let after = PersistedAgentSession::decode_json(&row_after.state_json).unwrap();
    // `transaction::prepare` prunes revoked OwnerSelection records from live
    // `file_scope.records()` once the immutable FileScopeUpdated audit event is written;
    // the re-upload creates a fresh Approved record with a new request_id.
    assert_eq!(after.file_scope.records().len(), 1);
    assert_eq!(
        after.file_scope.records()[0].state,
        DirectoryConsentState::Approved
    );
    let second_req_id = &after.device_uploads[1].directory_request_id;
    assert_ne!(second_req_id, &first_req_id);
    assert_eq!(
        &after.file_scope.records()[0].proposal.request_id,
        second_req_id
    );
    let revoke_events = agent_run_event::Entity::find()
        .filter(agent_run_event::Column::RunId.eq(&first.run_id))
        .filter(agent_run_event::Column::Kind.eq("file_scope_updated"))
        .all(&db)
        .await
        .unwrap();
    assert!(
        revoke_events
            .iter()
            .any(|ev| ev.payload_json.contains(&first_req_id))
    );
    let ui_refs_after = serde_json::to_value(&after.ui_references).unwrap();
    assert!(ui_refs_after.to_string().contains(second_req_id));
}
