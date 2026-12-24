use super::*;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
use desk_agent_protocol::AgentScope;
use desk_diagnose_core::{
    conversation_attachment::batch::{DeliveryIdentity, OutputPart, PartContent, prepare_delivery},
    session::AgentSessionSurface,
};
use sea_orm::Schema;

#[tokio::test]
async fn local_attachments_are_durable_scoped_atomic_and_do_not_resurrect() {
    let directory =
        std::env::temp_dir().join(format!("attachment-store-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let url = crate::db::path_to_sqlite_url(&directory.join("test.db"));
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    let schema = Schema::new(db.get_database_backend());
    db.execute(&schema.entity_table(agent_session::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_goal_run::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(attachment::Entity))
        .await
        .unwrap();
    let scope = AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session =
        PersistedAgentSession::new("conversation", "owner", "device", 1, scope, "now");
    session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
    agent_session::ActiveModel {
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(session.version),
        lease_token: Set(session.lease_token as i64),
        created_at: Set(desk_agent_data_store::datetime::utc_now()),
        updated_at: Set(desk_agent_data_store::datetime::utc_now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let prepared = prepare_delivery(
        &DeliveryIdentity {
            conversation_id: "conversation",
            actor_id: "owner",
            device_id: "device",
            message_id: "message",
            tool_call_id: "call",
        },
        vec![
            OutputPart {
                name: "stdout".into(),
                content: PartContent::Text("x".repeat(34000)),
                source_truncated: false,
            },
            OutputPart {
                name: "stderr".into(),
                content: PartContent::Text("e".repeat(35000)),
                source_truncated: false,
            },
        ],
        1,
    )
    .unwrap();
    let saved = store_batch(&db, &session, &prepared.attachments)
        .await
        .unwrap();
    assert_eq!(saved.len(), 2);
    assert_eq!(usage(&db, "conversation", "owner").await.unwrap(), 69000);
    let id = &saved[0].attachment_id;
    let original_time = saved[0].last_accessed_at_unix_ms;
    assert_eq!(
        read(&db, "conversation", "owner", id, false)
            .await
            .unwrap()
            .content
            .len(),
        34000
    );
    assert_eq!(
        list(&db, "conversation", "owner", None)
            .await
            .unwrap()
            .iter()
            .find(|m| &m.attachment_id == id)
            .unwrap()
            .last_accessed_at_unix_ms,
        original_time
    );
    let retry = store_batch(&db, &session, &prepared.attachments)
        .await
        .unwrap();
    assert_eq!(retry, saved);
    // Reusing an attachment id for other bytes of the same size is rejected.
    let mut changed = prepared.attachments.clone();
    changed[0].content = vec![b'y'; 34000];
    assert!(store_batch(&db, &session, &changed).await.is_err());
    let mut stale = session.clone();
    stale.version += 1;
    assert!(
        store_batch(&db, &stale, &prepared.attachments)
            .await
            .is_err()
    );
    assert!(
        read(&db, "conversation", "another_owner", id, true)
            .await
            .is_err()
    );
    assert!(
        read(&db, "another_conversation", "owner", id, true)
            .await
            .is_err()
    );
    assert!(
        delete(
            &db,
            "conversation",
            "owner",
            &[id.clone(), "missing".into()]
        )
        .await
        .is_err()
    );
    assert!(read(&db, "conversation", "owner", id, false).await.is_ok());
    db.close().await.unwrap();
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    assert_eq!(
        read(&db, "conversation", "owner", id, true)
            .await
            .unwrap()
            .content,
        vec![b'x'; 34000]
    );
    delete(&db, "conversation", "owner", std::slice::from_ref(id))
        .await
        .unwrap();
    assert_eq!(usage(&db, "conversation", "owner").await.unwrap(), 35000);
    assert!(
        read(&db, "conversation", "owner", id, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("deleted")
    );
    cleanup(&db).await.unwrap();
    assert!(
        store_batch(&db, &session, &prepared.attachments)
            .await
            .is_err()
    );
    let tombstone = list(&db, "conversation", "owner", None)
        .await
        .unwrap()
        .into_iter()
        .find(|m| &m.attachment_id == id)
        .unwrap();
    assert!(matches!(
        tombstone.availability,
        Availability::Deleted { .. }
    ));
    let root = content_root(&db).await.unwrap();
    for index in 0..1100 {
        std::fs::write(root.join(format!("unmanaged-{index}")), b"keep").unwrap();
    }
    let orphan_key = write_content(&root, b"uncommitted content").await.unwrap();
    let temporary = root.join(format!(".{}.42.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temporary, b"interrupted durable write").unwrap();
    for _ in 0..4 {
        cleanup(&db).await.unwrap();
    }
    assert!(!content_path(&root, &orphan_key).unwrap().exists());
    assert!(!temporary.exists());
    assert!(root.join("unmanaged-1099").exists());
    assert_eq!(
        read(&db, "conversation", "owner", &saved[1].attachment_id, false)
            .await
            .unwrap()
            .content
            .len(),
        35000
    );

    let image = prepare_delivery(
        &DeliveryIdentity {
            conversation_id: "conversation",
            actor_id: "owner",
            device_id: "device",
            message_id: "image-message",
            tool_call_id: "image-call",
        },
        vec![OutputPart {
            name: "image".into(),
            content: PartContent::ImageDataUrl("data:image/png;base64,AQID".into()),
            source_truncated: false,
        }],
        2,
    )
    .unwrap();
    let before_image = usage(&db, "conversation", "owner").await.unwrap();
    let image_saved = store_batch(&db, &session, &image.attachments)
        .await
        .unwrap();
    assert_eq!(
        usage(&db, "conversation", "owner").await.unwrap(),
        before_image + 3
    );
    let images = list_images(&db, "conversation", "owner", None)
        .await
        .unwrap();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].attachment_id, image_saved[0].attachment_id);
    assert_eq!(
        image_id_by_call(&db, "conversation", "owner", "image-call")
            .await
            .unwrap(),
        images[0].attachment_id
    );
    assert!(
        image_id_by_call(&db, "conversation", "other", "image-call")
            .await
            .is_err()
    );
    delete(
        &db,
        "conversation",
        "owner",
        &[images[0].attachment_id.clone()],
    )
    .await
    .unwrap();
    assert!(
        list_images(&db, "conversation", "owner", None)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        usage(&db, "conversation", "owner").await.unwrap(),
        before_image
    );
    assert!(
        read(&db, "conversation", "owner", &images[0].attachment_id, true)
            .await
            .is_err()
    );
    db.close().await.unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn owner_uploads_use_insert_in_two_mib_read_content_and_lru_unavailable_ids() {
    use desk_diagnose_core::conversation_attachment::{
        MAX_UPLOAD_BYTES,
        upload::{PreparedUpload, attachment_record},
    };
    let directory =
        std::env::temp_dir().join(format!("attachment-upload-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let url = crate::db::path_to_sqlite_url(&directory.join("test.db"));
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    let scope = AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = PersistedAgentSession::new("conv-up", "owner", "", 1, scope, "now");
    session.adopt_client_metadata(Some("client-up"), AgentSessionSurface::AiAgent);
    agent_session::ActiveModel {
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(session.version),
        lease_token: Set(session.lease_token as i64),
        created_at: Set(desk_agent_data_store::datetime::utc_now()),
        updated_at: Set(desk_agent_data_store::datetime::utc_now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    // Insert 50 x 2 MiB = 100 MiB (fills quota), then 1 more x 2 MiB to trigger LRU eviction of upload-0.
    let two_mib = vec![b'z'; MAX_UPLOAD_BYTES];
    let mut ids = Vec::new();
    for i in 0..51 {
        let id = format!("up-{i:02}");
        ids.push(id.clone());
        let prepared = PreparedUpload {
            file_name: format!("chunk-{i:02}.log"),
            kind: desk_diagnose_core::conversation_attachment::ContentKind::Text,
            media_type: "text/plain".into(),
            content: two_mib.clone(),
            size_bytes: MAX_UPLOAD_BYTES as u64,
            line_count: Some(1),
            width: None,
            height: None,
        };
        let record = attachment_record(
            &id,
            &session.conversation_id,
            &session.actor_id,
            &session.device_id,
            &format!("msg-{i:02}"),
            None,
            &prepared,
            1000 + i as u64,
        )
        .unwrap();
        let txn = crate::db::begin_write(&db, agent_session::Entity)
            .await
            .unwrap();
        insert_in(&txn, &session, &[record]).await.unwrap();
        txn.commit().await.unwrap();
    }

    // 2 MiB read_content succeeds for available attachment up-50.
    let latest = read(&db, "conv-up", "owner", &ids[50], false)
        .await
        .unwrap();
    assert_eq!(latest.content.len(), MAX_UPLOAD_BYTES);

    // up-00 was evicted by 100 MiB LRU quota -> unavailable_attachment_ids reports it (and missing IDs).
    let unavailable = unavailable_attachment_ids(
        &db,
        &session,
        &[ids[0].clone(), ids[50].clone(), "missing-id".into()],
    )
    .await
    .unwrap();
    assert_eq!(
        unavailable,
        std::collections::BTreeSet::from([ids[0].clone(), "missing-id".into()])
    );

    db.close().await.unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn cleanup_two_phase_crash_preserves_live_tombstones_and_drains_pending_delete() {
    let directory =
        std::env::temp_dir().join(format!("attachment-two-phase-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let url = crate::db::path_to_sqlite_url(&directory.join("test.db"));
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    let schema = Schema::new(db.get_database_backend());
    db.execute(&schema.entity_table(agent_session::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_goal_run::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(attachment::Entity))
        .await
        .unwrap();

    let scope = AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut live_session =
        PersistedAgentSession::new("live-conv", "owner", "device", 1, scope.clone(), "now");
    live_session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
    agent_session::ActiveModel {
        conversation_id: Set(live_session.conversation_id.clone()),
        actor_id: Set(live_session.actor_id.clone()),
        device_id: Set(live_session.device_id.clone()),
        state_json: Set(live_session.encode_json_for_storage().unwrap()),
        version: Set(live_session.version),
        lease_token: Set(live_session.lease_token as i64),
        created_at: Set(desk_agent_data_store::datetime::utc_now()),
        updated_at: Set(desk_agent_data_store::datetime::utc_now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let mut orphan_session =
        PersistedAgentSession::new("orphan-conv", "owner", "device", 1, scope, "now");
    orphan_session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
    agent_session::ActiveModel {
        conversation_id: Set(orphan_session.conversation_id.clone()),
        actor_id: Set(orphan_session.actor_id.clone()),
        device_id: Set(orphan_session.device_id.clone()),
        state_json: Set(orphan_session.encode_json_for_storage().unwrap()),
        version: Set(orphan_session.version),
        lease_token: Set(orphan_session.lease_token as i64),
        created_at: Set(desk_agent_data_store::datetime::utc_now()),
        updated_at: Set(desk_agent_data_store::datetime::utc_now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let live_prepared = prepare_delivery(
        &DeliveryIdentity {
            conversation_id: "live-conv",
            actor_id: "owner",
            device_id: "device",
            message_id: "m-live",
            tool_call_id: "c-live",
        },
        vec![OutputPart {
            name: "stdout".into(),
            content: PartContent::Text("live-data".repeat(4000)),
            source_truncated: false,
        }],
        1,
    )
    .unwrap();
    let live_saved = store_batch(&db, &live_session, &live_prepared.attachments)
        .await
        .unwrap();

    let orphan_prepared = prepare_delivery(
        &DeliveryIdentity {
            conversation_id: "orphan-conv",
            actor_id: "owner",
            device_id: "device",
            message_id: "m-orphan",
            tool_call_id: "c-orphan",
        },
        vec![OutputPart {
            name: "stdout".into(),
            content: PartContent::Text("orphan-data".repeat(4000)),
            source_truncated: false,
        }],
        1,
    )
    .unwrap();
    let orphan_saved = store_batch(&db, &orphan_session, &orphan_prepared.attachments)
        .await
        .unwrap();

    // Delete live attachment (leaves tombstone), delete orphan's parent session (row stays available=true).
    delete(
        &db,
        "live-conv",
        "owner",
        &[live_saved[0].attachment_id.clone()],
    )
    .await
    .unwrap();
    agent_session::Entity::delete_many()
        .filter(agent_session::Column::ConversationId.eq("orphan-conv"))
        .exec(&db)
        .await
        .unwrap();

    let root = content_root(&db).await.unwrap();
    let live_row = attachment::Entity::find_by_id(&live_saved[0].attachment_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let orphan_row = attachment::Entity::find_by_id(&orphan_saved[0].attachment_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let live_file = content_path(&root, live_row.content_key.as_deref().unwrap()).unwrap();
    let orphan_file = content_path(&root, orphan_row.content_key.as_deref().unwrap()).unwrap();
    assert!(live_file.exists());
    assert!(orphan_file.exists());

    // Simulate a leftover file in `.pending-delete/` from an interrupted Part 2 unlink.
    let pending_dir = root.join(".pending-delete");
    std::fs::create_dir_all(&pending_dir).unwrap();
    let leftover_pending = pending_dir.join("crashed-orphan");
    std::fs::write(&leftover_pending, b"leftover").unwrap();

    // Simulate concurrent slow `insert_in` holding the SQLite writer lock while cleanup runs.
    let writer_txn = crate::db::begin_write(&db, agent_session::Entity)
        .await
        .unwrap();
    let new_prepared = prepare_delivery(
        &DeliveryIdentity {
            conversation_id: "live-conv",
            actor_id: "owner",
            device_id: "device",
            message_id: "m-new",
            tool_call_id: "c-new",
        },
        vec![OutputPart {
            name: "stdout".into(),
            content: PartContent::Text("new-live".repeat(5000)),
            source_truncated: false,
        }],
        2,
    )
    .unwrap();
    let inserted = insert_in(&writer_txn, &live_session, &new_prepared.attachments)
        .await
        .unwrap();
    // Run cleanup while the write lock is still held, then commit insert_in cleanly.
    let cleanup_db = db.clone();
    let cleanup_handle = tokio::spawn(async move { cleanup(&cleanup_db).await });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    writer_txn.commit().await.unwrap();
    cleanup_handle.await.unwrap().unwrap();

    assert!(!live_file.exists());
    assert!(!orphan_file.exists());
    assert!(!leftover_pending.exists());

    // Live tombstone row stays present with content_key = None; orphan row is fully deleted.
    let live_tombstone = attachment::Entity::find_by_id(&live_saved[0].attachment_id)
        .one(&db)
        .await
        .unwrap()
        .expect("live session tombstone must remain");
    assert!(!live_tombstone.available);
    assert!(live_tombstone.content_key.is_none());
    assert!(
        attachment::Entity::find_by_id(&orphan_saved[0].attachment_id)
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );
    // Concurrent insert's live file was untouched.
    assert!(
        read(&db, "live-conv", "owner", &inserted[0].attachment_id, false)
            .await
            .is_ok()
    );

    db.close().await.unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn disk_orphan_cleanup_batches_rename_transactions_and_preserves_live_files() {
    let directory = std::env::temp_dir().join(format!(
        "attachment-store-batch-test-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let url = crate::db::path_to_sqlite_url(&directory.join("test.db"));
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    let schema = Schema::new(db.get_database_backend());
    db.execute(&schema.entity_table(agent_session::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_goal_run::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(attachment::Entity))
        .await
        .unwrap();

    let scope = AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = PersistedAgentSession::new("batch-conv", "owner", "device", 1, scope, "now");
    session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
    agent_session::ActiveModel {
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(session.version),
        lease_token: Set(session.lease_token as i64),
        created_at: Set(desk_agent_data_store::datetime::utc_now()),
        updated_at: Set(desk_agent_data_store::datetime::utc_now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let live_text = "live-batch-content-".repeat(2000);
    let prepared = prepare_delivery(
        &DeliveryIdentity {
            conversation_id: "batch-conv",
            actor_id: "owner",
            device_id: "device",
            message_id: "m-live",
            tool_call_id: "c-live",
        },
        vec![OutputPart {
            name: "stdout".into(),
            content: PartContent::Text(live_text.clone()),
            source_truncated: false,
        }],
        1,
    )
    .unwrap();
    let saved = store_batch(&db, &session, &prepared.attachments)
        .await
        .unwrap();

    let root = content_root(&db).await.unwrap();
    let mut orphan_keys = Vec::with_capacity(70);
    for index in 0..70u8 {
        let key = write_content(&root, &[index; 16]).await.unwrap();
        orphan_keys.push(key);
    }
    let temporary = root.join(format!(".{}.99.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temporary, b"interrupted temporary write").unwrap();

    cleanup(&db).await.unwrap();

    for key in &orphan_keys {
        assert!(
            !content_path(&root, key).unwrap().exists(),
            "orphan file {key} should be deleted"
        );
    }
    assert!(!temporary.exists());
    let pending_dir = root.join(".pending-delete");
    if pending_dir.exists() {
        assert!(
            std::fs::read_dir(&pending_dir).unwrap().next().is_none(),
            ".pending-delete should have no leftover files"
        );
    }
    assert_eq!(
        read(&db, "batch-conv", "owner", &saved[0].attachment_id, false)
            .await
            .unwrap()
            .content,
        live_text.as_bytes()
    );

    db.close().await.unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn list_images_excludes_owner_uploaded_images() {
    use desk_diagnose_core::conversation_attachment::{
        ContentKind,
        upload::{PreparedUpload, attachment_record},
    };
    let directory =
        std::env::temp_dir().join(format!("attachment-filter-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let url = crate::db::path_to_sqlite_url(&directory.join("test.db"));
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    let scope = AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = PersistedAgentSession::new("conv-filter", "owner", "device", 1, scope, "now");
    session.adopt_client_metadata(Some("client-filter"), AgentSessionSurface::AiAgent);
    agent_session::ActiveModel {
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(session.version),
        lease_token: Set(session.lease_token as i64),
        created_at: Set(desk_agent_data_store::datetime::utc_now()),
        updated_at: Set(desk_agent_data_store::datetime::utc_now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let tool_image = prepare_delivery(
        &DeliveryIdentity {
            conversation_id: "conv-filter",
            actor_id: "owner",
            device_id: "device",
            message_id: "tool-img-msg",
            tool_call_id: "call-shot",
        },
        vec![OutputPart {
            name: "image".into(),
            content: PartContent::ImageDataUrl("data:image/png;base64,AQID".into()),
            source_truncated: false,
        }],
        2,
    )
    .unwrap();
    let saved_tool = store_batch(&db, &session, &tool_image.attachments)
        .await
        .unwrap();

    let png = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00,
    ];
    let prepared = PreparedUpload {
        file_name: "owner.png".into(),
        kind: ContentKind::Image,
        media_type: "image/png".into(),
        size_bytes: png.len() as u64,
        content: png,
        line_count: None,
        width: Some(1),
        height: Some(1),
    };
    let owner_part = attachment_record(
        "owner-upload-img",
        &session.conversation_id,
        "owner",
        "device",
        "msg-owner",
        None,
        &prepared,
        1000,
    )
    .unwrap();
    let txn = crate::db::begin_write(&db, agent_session::Entity)
        .await
        .unwrap();
    insert_in(&txn, &session, &[owner_part]).await.unwrap();
    txn.commit().await.unwrap();

    let tool_images = list_images(&db, "conv-filter", "owner", None)
        .await
        .unwrap();
    assert_eq!(tool_images.len(), 1);
    assert_eq!(tool_images[0].attachment_id, saved_tool[0].attachment_id);

    let owner_read = read(&db, "conv-filter", "owner", "owner-upload-img", false)
        .await
        .unwrap();
    assert_eq!(owner_read.metadata.kind, ContentKind::Image);
    assert!(owner_read.metadata.image_source.is_none());

    db.close().await.unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}
