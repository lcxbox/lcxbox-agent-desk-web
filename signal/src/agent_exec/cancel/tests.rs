use super::*;
use crate::capability_grant_store::{self, CapabilityDispatchPayload, PreparedCapabilityPayload};
use crate::entity::{
    agent_action_item as work, agent_capability_dispatch_outbox as outbox,
    agent_grant_reservation as reservation,
};
use desk_agent_protocol::{
    capability_grant::CapabilityRiskTier,
    capability_provider::CapabilityEffect,
    data_lineage::{RetentionBoundary, Sensitivity},
};
use sea_orm::{ActiveModelTrait, Set};
use sha2::{Digest, Sha256};

async fn fixture() -> (DatabaseConnection, i64) {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    let now = desk_agent_data_store::datetime::utc_now();
    let tool = desk_agent_protocol::tool_names::COMMAND_RUN;
    let origin = desk_diagnose_core::action_result::ActionResultOrigin {
        schema_version: 1,
        command_completion: None,
        turn_fence: desk_diagnose_core::action_turn_fence::AgentTurnFence {
            desktop: None,
            schema_version: 1,
            conversation_id: "child".into(),
            turn_id: "turn".into(),
            actor_id: "1".into(),
            device_id: "original-device".into(),
            input_revision: 1,
            lease_token: 1,
            control_revision: 1,
        },
        tool_call_id: "model-call".into(),
        provider_id: "provider".into(),
        tool_name: tool.into(),
        source_object_id: "source".into(),
        source_envelope_ids: vec!["evidence".into()],
        sensitivity: Sensitivity::Sensitive,
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: true,
        },
        ephemeral: false,
    };
    let authority = desk_diagnose_core::provider_preflight::ObservedCapabilityAuthority {
        target_session_id: None,
        envelope_ids: vec!["evidence".into()],
        provider_id: "provider".into(),
        capability_id: "command".into(),
        tool_name: tool.into(),
        tool_schema_version: 1,
        effect: CapabilityEffect::RunCommand,
        risk_tier: CapabilityRiskTier::R2,
        canonical_input_sha256: format!("{:x}", Sha256::digest(b"{}")),
        resources: vec![],
        operations: vec![],
        export_destinations: vec![],
    };
    let prepared = PreparedCapabilityPayload {
        proposal: None,
        observed_authority: authority.clone(),
        source: desk_diagnose_core::file_model_input::CallAuthority::Grant("grant".into()),
        window_digest: None,
        reservation_id: "reservation".into(),
        call_id: "exec-request".into(),
        generation: 1,
        input_revision: 1,
        input_watermark: 1,
        canonical_input_json: "{}".into(),
        canonical_input_digest_sha256: authority.canonical_input_sha256.clone(),
        provider_id: "provider".into(),
        capability_id: "command".into(),
        tool_name: tool.into(),
    };
    let generation = "capability:exec-request:1";
    let work = work::ActiveModel {
        kind: Set(capability_grant_store::CAPABILITY_WORK_KIND.into()),
        action_request_id: Set("exec-request".into()),
        conversation_id: Set("child".into()),
        turn_id: Set("turn".into()),
        tool_call_id: Set("exec-request".into()),
        actor_id: Set("1".into()),
        target_device_id: Set("original-device".into()),
        status: Set(capability_grant_store::CAPABILITY_WORK_DISPATCHING.into()),
        attempt: Set(1),
        execution_id: Set(Some(generation.into())),
        dispatched_attempt: Set(Some(1)),
        dispatch_intent_at: Set(Some(now)),
        draft_hash: Set(prepared.canonical_input_digest_sha256.clone()),
        policy_revision: Set(1),
        is_side_effecting: Set(true),
        payload_json: Set(serde_json::to_string(&prepared).unwrap()),
        payload_schema_version: Set(3),
        completion_event_id: Set("completion".into()),
        completion_delivery_state: Set("pending".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let payload = CapabilityDispatchPayload {
        authorization: None,
        observed_authority: authority,
        command_origin: Some(origin),
        command_receipt: None,
        command_export: None,
        command_snapshot_roots: Vec::new(),
        dispatch_id: generation.into(),
        source: prepared.source.clone(),
        window_digest: None,
        reservation_id: prepared.reservation_id.clone(),
        work_id: work.id,
        call_id: prepared.call_id.clone(),
        generation: prepared.generation,
        input_revision: prepared.input_revision,
        input_watermark: prepared.input_watermark,
        canonical_input_json: prepared.canonical_input_json.clone(),
        canonical_input_digest_sha256: prepared.canonical_input_digest_sha256.clone(),
        provider_id: prepared.provider_id.clone(),
        capability_id: prepared.capability_id.clone(),
        tool_name: prepared.tool_name.clone(),
    };
    outbox::ActiveModel {
        dispatch_id: Set(generation.into()),
        call_id: Set(prepared.call_id.clone()),
        work_id: Set(work.id),
        reservation_id: Set(prepared.reservation_id.clone()),
        generation: Set(1),
        state: Set("sending".into()),
        payload_json: Set(serde_json::to_string(&payload).unwrap()),
        payload_schema_version: Set(2),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    reservation::ActiveModel {
        reservation_id: Set(prepared.reservation_id.clone()),
        origin_reservation_id: Set(Some(prepared.reservation_id.clone())),
        grant_id: Set(prepared.source.grant_id().map(str::to_owned)),
        run_id: Set("child".into()),
        call_id: Set(prepared.call_id),
        work_id: Set(work.id),
        canonical_input_digest_sha256: Set(prepared.canonical_input_digest_sha256),
        state: Set(capability_grant_store::RESERVATION_STATUS_COMMITTED.into()),
        generation: Set(1),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let row = crate::agent_exec_store::SignalAgentExecStore::new(db.clone())
        .create(
            "exec-request",
            generation,
            "child",
            "model-call",
            "original-host",
            "original-device",
            now + desk_agent_data_store::datetime::database_interval(
                jiff::SignedDuration::from_mins(1),
            ),
        )
        .await
        .unwrap();
    let mut active: task::ActiveModel = row.into();
    active.cancel_requested_at = Set(Some(now));
    active.cancel_requested_by = Set(Some("1".into()));
    let row = active.update(&db).await.unwrap();
    (db, row.id)
}

#[tokio::test]
async fn cancelled_child_native_stop_uses_frozen_origin_without_current_parent_session() {
    let (db, id) = fixture().await;
    let before = task::Entity::find_by_id(id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let selected = candidate(&db, id).await.unwrap().unwrap();
    assert_eq!(selected.target_connection_id, "original-host");
    assert_eq!(selected.audience, "original-device");
    assert_eq!(selected.origin.turn_fence.conversation_id, "child");
    assert_eq!(
        task::Entity::find_by_id(id)
            .one(&db)
            .await
            .unwrap()
            .unwrap(),
        before
    );
    let dispatcher =
        SignalCommandCancelDispatcher::new(db.clone(), Arc::new(SharedConnectionMap::default()));
    assert_eq!(dispatcher.scan_once(0).await.unwrap(), (None, 0));
    assert_eq!(
        task::Entity::find_by_id(id)
            .one(&db)
            .await
            .unwrap()
            .unwrap(),
        before
    );
}

#[tokio::test]
async fn stop_rejects_changed_requester_and_dispatched_origin() {
    let (db, id) = fixture().await;
    let original = task::Entity::find_by_id(id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut wrong: task::ActiveModel = original.clone().into();
    wrong.cancel_requested_by = Set(Some("different-owner".into()));
    wrong.update(&db).await.unwrap();
    assert!(candidate(&db, id).await.is_err());
    let mut restored: task::ActiveModel = original.into();
    restored.cancel_requested_by = Set(Some("1".into()));
    restored.tool_call_id = Set("replacement-call".into());
    restored.update(&db).await.unwrap();
    assert!(candidate(&db, id).await.is_err());
}

#[tokio::test]
async fn desired_cancel_and_unknown_receipt_do_not_prevent_late_actual_result() {
    let (db, id) = fixture().await;
    let before = task::Entity::find_by_id(id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let store = crate::agent_exec_store::SignalAgentExecStore::new(db.clone());
    let unknown = EdgeExecDisposition::ExecutionStateUnknown {
        reason: "original worker receipt delayed".into(),
    };
    let uncertain = store
        .finalize("original-host", &before.execution_generation, &unknown)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(uncertain.status, "unknown");
    // Unadmitted file_changes reported during cancel/reconcile must be stripped.
    let mut bad_disposition = EdgeExecDisposition::Executed {
        outcome: desk_agent_protocol::AgentOutcome::Ok(desk_agent_protocol::OperationOutput::Exec(
            desk_agent_protocol::ExecOutput {
                started: true,
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                exit_code: Some(0),
                streams: desk_agent_protocol::ExecOutputStreams::Split {
                    stdout: "ok".into(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 0,
                    stderr_total_bytes: 0,
                },
                duration_ms: 1,
                redactions: vec![],
                file_changes: Some(desk_agent_protocol::exec::ExecFileChanges {
                    snapshot: desk_agent_protocol::exec::ExecSnapshotOutcome::Taken,
                    recovery_id: Some("c".repeat(64)),
                    started_at_unix_ms: 1,
                    finished_at_unix_ms: 2,
                    roots: vec![desk_agent_protocol::exec::ExecFileChangeRoot {
                        root: desk_agent_protocol::exec::ExecSnapshotRoot::Cwd {
                            path: "/unauthorized".into(),
                        },
                        directory: desk_agent_protocol::computer_use::ObjectRef {
                            token: "cwd-ref".into(),
                            snapshot_id: "snap".into(),
                            object_kind: desk_agent_protocol::computer_use::ObjectKind::Directory,
                        },
                    }],
                    changes: vec![],
                    truncated: false,
                }),
            },
        )),
    };
    store
        .admit_file_changes(&before.execution_generation, &mut bad_disposition)
        .await;
    let EdgeExecDisposition::Executed {
        outcome:
            desk_agent_protocol::AgentOutcome::Ok(desk_agent_protocol::OperationOutput::Exec(out)),
    } = bad_disposition
    else {
        panic!("expected executed outcome");
    };
    assert!(out.file_changes.is_none());
    assert!(candidate(&db, id).await.unwrap().is_some());
    store
        .consume_event(&before.event_id, &uncertain.status)
        .await
        .unwrap();
    let actual = EdgeExecDisposition::Executed {
        outcome: AgentOutcome::Err(safe(
            AgentErrorKind::Cancelled,
            "original process tree stopped",
        )),
    };
    assert!(
        store
            .finalize("replacement-host", &before.execution_generation, &actual)
            .await
            .unwrap()
            .is_none()
    );
    let done = store
        .finalize("original-host", &before.execution_generation, &actual)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, "done");
    assert_eq!(
        done.delivery_state,
        crate::agent_exec_store::DELIVERY_PENDING
    );
    assert_eq!(done.cancel_requested_at, before.cancel_requested_at);
    assert_eq!(done.deadline, before.deadline);
    assert!(candidate(&db, id).await.unwrap().is_none());
    assert_eq!(
        store
            .finalize("original-host", &before.execution_generation, &unknown)
            .await
            .unwrap()
            .unwrap(),
        done
    );
}

/// The original dispatch connection is gone and the device reconnected: the
/// stop goes to its current connection, and that connection's final answer
/// settles the task.
#[actix_web::test]
async fn a_stop_reaches_the_device_on_its_new_connection() {
    let (db, id) = fixture().await;
    let connections = Arc::new(SharedConnectionMap::new_oss());
    let host = crate::command_policy::tests::owner_host(
        "replacement-host",
        "original-device",
        &["bash"],
        None,
    )
    .await;
    connections
        .write()
        .await
        .insert("replacement-host".into(), host);
    let pending = global_agent_exec_pending();
    let generation = task::Entity::find_by_id(id)
        .one(&db)
        .await
        .unwrap()
        .unwrap()
        .execution_generation;
    let answer = {
        let generation = generation.clone();
        actix_web::rt::spawn(async move {
            let stopped = serde_json::to_string(&AgentOutcome::Err(safe(
                AgentErrorKind::Cancelled,
                "stopped on the new connection",
            )))
            .unwrap();
            loop {
                if pending.answer_pending(
                    "replacement-host",
                    ExecStateReplyPayload {
                        execution_generation: generation.clone(),
                        state: ExecState::Terminal,
                        containment_identity: None,
                        running_ms: None,
                        detail: None,
                        result_json: Some(stopped.clone()),
                        output_tail: None,
                    },
                ) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
    };
    let dispatcher = SignalCommandCancelDispatcher::new(db.clone(), connections);
    assert_eq!(dispatcher.scan_once(0).await.unwrap(), (None, 1));
    answer.await.unwrap();
    let settled = task::Entity::find_by_id(id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.status, "done");
    assert!(
        settled
            .result_text
            .unwrap()
            .contains("stopped on the new connection")
    );
    assert!(candidate(&db, id).await.unwrap().is_none());
}

#[actix_web::test]
async fn incompatible_target_does_not_send_cancel_or_falsely_complete() {
    let (db, id) = fixture().await;
    let connections = Arc::new(SharedConnectionMap::new_oss());
    let mut host = crate::command_policy::tests::owner_host(
        "replacement-host",
        "original-device",
        &["bash"],
        None,
    )
    .await;
    let mut model = (*host.model).clone();
    model.version_info.as_mut().unwrap().api_version = 0;
    host.model = Arc::new(model);
    connections
        .write()
        .await
        .insert("replacement-host".into(), host);
    let dispatcher = SignalCommandCancelDispatcher::new(db.clone(), connections);
    assert_eq!(dispatcher.scan_once(0).await.unwrap(), (None, 0));
    let still_pending = task::Entity::find_by_id(id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(still_pending.status, "done");
    assert!(candidate(&db, id).await.unwrap().is_some());
}
