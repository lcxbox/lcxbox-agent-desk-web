//! Original decision replay through production event/session/grant storage.
use super::*;
use actix_web::web;

mod durable;
mod group;
mod http;
mod scheduled;

async fn seed(db: DatabaseConnection) -> (SignalAgentSessionStore, Vec<PermissionDecisionItem>) {
    crate::db::initialize_schema(&db).await.unwrap();
    let store = SignalAgentSessionStore::new(db).with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    SignalAgentRunEventStore::new(store.db.clone())
        .append_user_followup(&followup("input-1", "user-1", "inspect the target"))
        .await
        .unwrap();
    let mut session = store.claim_turn(claim("permission-turn")).await.unwrap();
    let request = PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "permission-1".into(),
        input_revision: 1,
        state: PermissionRequestState::Pending,
        items: ["first", "second"]
            .into_iter()
            .map(|id| GrantRequestItem {
                command_confirmation: None,
                selected_device_target: Some(
                    desk_diagnose_core::request_devices::SelectedDeviceTarget {
                        device_id: "device-1".to_owned(),
                        target_ref: "device-1".to_owned(),
                        connection_id: "host".into(),
                        readiness_revision: 1,
                    },
                ),
                launch_confirmation: None,
                skill_materialize_confirmation: None,
                item_id: id.into(),
                provider_id: "desktop.session".into(),
                tool_name: "inspect_desktop_session".into(),
                expected_effect: CapabilityEffect::ReadDevice,
                resource_scope: vec!["target:device-1".into()],
                operation_scope: vec!["observe".into()],
                export_destinations: vec![],
                canonical_input_json: None,
                canonical_input_digest_sha256: None,
                suggested_ttl_seconds: 300,
                suggested_max_uses: 2,
                reason: "Inspect selected target".into(),
            })
            .collect(),
        created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        group: None,
    };
    session.add_permission_request(request.clone()).unwrap();
    session.last_event_seq += 1;
    let event = PermissionRequestedEvent {
        approval_mode_revision: None,
        event: AgentRunEvent {
            schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
            event_id: "requested-1".into(),
            run_id: session.conversation_id.clone(),
            event_seq: session.last_event_seq,
            input_revision: 1,
            kind: AgentRunEventKind::PermissionRequested,
            correlation_id: Some(request.request_id.clone()),
            source_envelope_ids: vec![],
            result_envelope_ids: vec![],
            created_at: request.created_at.clone(),
        },
        request,
    };
    store
        .save_permission_request(&mut session, &event)
        .await
        .unwrap();
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store.save(&mut session).await.unwrap();
    let decisions = vec![
        PermissionDecisionItem {
            item_id: "first".into(),
            decision: PermissionItemDecision::Approve {
                resource_scope: vec!["target:device-1".into()],
                operation_scope: vec!["observe".into()],
                export_destinations: vec![],
                ttl_seconds: 120,
                max_uses: 1,
            },
        },
        PermissionDecisionItem {
            item_id: "second".into(),
            decision: PermissionItemDecision::Deny,
        },
    ];
    (store, decisions)
}

async fn decide(
    store: &SignalAgentSessionStore,
    decisions: &[PermissionDecisionItem],
    ready: bool,
) -> Result<PermissionDecisionOutcome, AgentError> {
    decide_expected(store, decisions, ready, None).await
}

#[tokio::test]
async fn owner_scoped_decision_projection_keeps_the_recorded_source_and_items() {
    let (store, decisions) = seed(
        crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap(),
    )
    .await;
    decide(&store, &decisions, true).await.unwrap();
    let subject = PermissionDecisionSubject {
        conversation_id: "conversation-1",
        actor_id: "1",
        device_id: "device-1",
    };
    let event = store
        .permission_decision_event(subject, "permission-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.items, decisions);
    assert!(matches!(
        event.decision_source,
        desk_diagnose_core::dynamic_run::PermissionDecisionSource::UserDecision
    ));
    assert!(
        store
            .permission_decision_event(
                PermissionDecisionSubject {
                    conversation_id: "conversation-1",
                    actor_id: "another-owner",
                    device_id: "device-1",
                },
                "permission-1"
            )
            .await
            .is_err()
    );
}

/// The device reconnected after the request: the owner's approval is recorded
/// as a system refusal the model sees, nothing is granted, and the turn resumes.
/// Readiness for the old connection is gone, which the refusal does not need.
#[tokio::test]
async fn approving_a_stale_device_request_records_a_system_refusal() {
    use desk_diagnose_core::dynamic_run::PermissionDecisionSource;
    use desk_diagnose_core::permission_grant::StaleApprovalTarget;
    let (store, decisions) = seed(
        crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap(),
    )
    .await;
    let decided = decide_target(
        &store,
        &decisions,
        false,
        None,
        Some(StaleApprovalTarget::Reconnected),
    )
    .await
    .unwrap();
    assert!(decided.newly_recorded);
    assert_eq!(decided.state, PermissionRequestState::Denied);
    let event = store
        .permission_decision_event(
            PermissionDecisionSubject {
                conversation_id: "conversation-1",
                actor_id: "1",
                device_id: "device-1",
            },
            "permission-1",
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        &event.decision_source,
        PermissionDecisionSource::SystemDecision { reason_code, .. }
            if reason_code == StaleApprovalTarget::RECONNECTED_CODE
    ));
    assert!(
        event
            .items
            .iter()
            .all(|item| item.decision == PermissionItemDecision::Deny)
    );
}

/// An owner who refuses a stale request keeps their own refusal.
#[tokio::test]
async fn refusing_a_stale_device_request_stays_the_owners_decision() {
    use desk_diagnose_core::dynamic_run::PermissionDecisionSource;
    let (store, decisions) = seed(
        crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap(),
    )
    .await;
    let refusals = decisions
        .iter()
        .map(|item| PermissionDecisionItem {
            item_id: item.item_id.clone(),
            decision: PermissionItemDecision::Deny,
        })
        .collect::<Vec<_>>();
    decide_target(
        &store,
        &refusals,
        false,
        None,
        Some(desk_diagnose_core::permission_grant::StaleApprovalTarget::StateChanged),
    )
    .await
    .unwrap();
    let event = store
        .permission_decision_event(
            PermissionDecisionSubject {
                conversation_id: "conversation-1",
                actor_id: "1",
                device_id: "device-1",
            },
            "permission-1",
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        event.decision_source,
        PermissionDecisionSource::UserDecision
    ));
}

async fn decide_expected(
    store: &SignalAgentSessionStore,
    decisions: &[PermissionDecisionItem],
    ready: bool,
    expected: Option<&str>,
) -> Result<PermissionDecisionOutcome, AgentError> {
    decide_target(store, decisions, ready, expected, None).await
}

async fn decide_target(
    store: &SignalAgentSessionStore,
    decisions: &[PermissionDecisionItem],
    ready: bool,
    expected: Option<&str>,
    stale: Option<desk_diagnose_core::permission_grant::StaleApprovalTarget>,
) -> Result<PermissionDecisionOutcome, AgentError> {
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let inventory = [CapabilityAvailability {
        provider_id: "desktop.session".into(),
        capability_id: "desktop.session.inspect".into(),
        tool_name: "inspect_desktop_session".into(),
        compiled: true,
        enabled: true,
        connected: ready,
        ready,
        reason: None,
    }];
    store
        .decide_permission_request_with_expected_request(
            PermissionDecisionSubject {
                conversation_id: "conversation-1",
                actor_id: "1",
                device_id: "device-1",
            },
            "permission-1",
            decisions.to_vec(),
            PermissionGrantIssuanceContext {
                surface: ProductSurface::OssPersonalOwner,
                registry: &registry,
                inventory: &inventory,
                readiness_revision: u64::from(ready),
                now_unix_ms: if ready { 1_000 } else { 999_999 },
                implicit_fresh_object_refs: &[],
            },
            &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            expected,
            stale,
        )
        .await
}

async fn replay(
    store: &SignalAgentSessionStore,
    decisions: &[PermissionDecisionItem],
) -> Result<Option<PermissionRequestState>, AgentError> {
    store
        .replay_permission_decision("conversation-1", "1", "device-1", "permission-1", decisions)
        .await
}

async fn state(
    store: &SignalAgentSessionStore,
) -> (
    Vec<agent_session::Model>,
    Vec<agent_run_event::Model>,
    Vec<agent_capability_grant::Model>,
) {
    (
        agent_session::Entity::find()
            .order_by_asc(agent_session::Column::Id)
            .all(&store.db)
            .await
            .unwrap(),
        agent_run_event::Entity::find()
            .order_by_asc(agent_run_event::Column::Id)
            .all(&store.db)
            .await
            .unwrap(),
        agent_capability_grant::Entity::find()
            .order_by_asc(agent_capability_grant::Column::Id)
            .all(&store.db)
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn decision_expected_request_rejects_stale_runs_without_writes() {
    let (store, decisions) = seed(
        crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap(),
    )
    .await;
    let before = state(&store).await;
    for expected in ["", "other-occurrence", &"x".repeat(257)] {
        assert!(
            decide_expected(&store, &decisions, true, Some(expected))
                .await
                .is_err()
        );
        assert_eq!(state(&store).await, before);
    }
    let expected = "request-permission-turn";
    assert!(
        decide_expected(&store, &decisions, true, Some(expected))
            .await
            .unwrap()
            .newly_recorded
    );
    assert!(
        !decide_expected(&store, &decisions, true, Some(expected))
            .await
            .unwrap()
            .newly_recorded
    );
    SignalAgentRunEventStore::new(store.db.clone())
        .append_user_followup(&followup("input-2", "user-2", "do something else"))
        .await
        .unwrap();
    store.claim_turn(claim("new-turn")).await.unwrap();
    let before = state(&store).await;
    assert!(
        decide_expected(&store, &decisions, true, Some(expected))
            .await
            .is_err()
    );
    assert_eq!(state(&store).await, before);
}

#[tokio::test]
async fn original_decision_replays_after_revoke_expiry_new_input_and_active_turn_without_writes() {
    let (store, mut decisions) = seed(
        crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(replay(&store, &decisions).await.unwrap(), None);
    let first = decide(&store, &decisions, true).await.unwrap();
    assert!(first.newly_recorded);
    assert_eq!(first.state, PermissionRequestState::PartiallyApproved);
    decisions.reverse();
    let saved = state(&store).await;
    assert_eq!(replay(&store, &decisions).await.unwrap(), Some(first.state));
    assert_eq!(state(&store).await, saved);
    let grant = &saved.2[0];
    crate::capability_grant_store::SignalCapabilityGrantStore::new(store.db.clone())
        .revoke(
            &grant.grant_id,
            "1",
            "device-1",
            2_000,
            "Owner revoked access",
        )
        .await
        .unwrap();
    SignalAgentRunEventStore::new(store.db.clone())
        .append_user_followup(&followup("input-2", "user-2", "do something else"))
        .await
        .unwrap();
    store.claim_turn(claim("new-turn")).await.unwrap();
    let saved = state(&store).await;
    let replayed = decide(&store, &decisions, false).await.unwrap();
    assert!(!replayed.newly_recorded);
    assert_eq!(replayed.state, first.state);
    assert_eq!(replay(&store, &decisions).await.unwrap(), Some(first.state));
    assert_eq!(state(&store).await, saved);
}

#[tokio::test]
async fn changed_or_incomplete_decisions_and_foreign_subjects_cannot_replay() {
    let (store, decisions) = seed(
        crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap(),
    )
    .await;
    decide(&store, &decisions, true).await.unwrap();
    let saved = state(&store).await;
    for change in [
        "deny",
        "scope",
        "operation",
        "ttl",
        "uses",
        "duplicate",
        "missing",
    ] {
        let mut changed = decisions.clone();
        if change == "deny" {
            changed[0].decision = PermissionItemDecision::Deny;
        } else if change == "duplicate" {
            changed[1] = changed[0].clone();
        } else if change == "missing" {
            changed.pop();
        } else if let PermissionItemDecision::Approve {
            resource_scope,
            operation_scope,
            ttl_seconds,
            max_uses,
            ..
        } = &mut changed[0].decision
        {
            match change {
                "scope" => resource_scope.clear(),
                "operation" => operation_scope.clear(),
                "ttl" => *ttl_seconds = 60,
                "uses" => *max_uses = 2,
                _ => unreachable!(),
            }
        }
        assert!(replay(&store, &changed).await.is_err(), "{change}");
        assert!(decide(&store, &changed, true).await.is_err(), "{change}");
    }
    for (run, actor, device) in [
        ("other-run", "1", "device-1"),
        ("conversation-1", "other", "device-1"),
        ("conversation-1", "1", "other-device"),
    ] {
        assert!(
            store
                .replay_permission_decision(run, actor, device, "permission-1", &decisions)
                .await
                .is_err()
        );
    }
    assert_eq!(state(&store).await, saved);
}

#[tokio::test]
async fn damaged_or_missing_original_facts_never_manufacture_a_receipt() {
    for change in [
        "version",
        "actor",
        "sequence",
        "sources",
        "timestamp",
        "payload",
        "state",
        "requested",
        "missing",
        "duplicate",
        "subject_column",
    ] {
        let (store, decisions) = seed(
            crate::config::test_support::Database::connect("sqlite::memory:")
                .await
                .unwrap(),
        )
        .await;
        decide(&store, &decisions, true).await.unwrap();
        let saved = state(&store).await;
        let row = saved
            .1
            .iter()
            .find(|row| row.kind == "permission_decided")
            .unwrap();
        if change == "missing" {
            agent_run_event::Entity::delete_by_id(row.id)
                .exec(&store.db)
                .await
                .unwrap();
        } else if change == "requested" {
            agent_run_event::Entity::delete_many()
                .filter(agent_run_event::Column::Kind.eq("permission_requested"))
                .exec(&store.db)
                .await
                .unwrap();
        } else if change == "subject_column" {
            agent_session::Entity::update_many()
                .col_expr(agent_session::Column::DeviceId, Expr::value("other-device"))
                .exec(&store.db)
                .await
                .unwrap();
        } else {
            let mut changed: agent_run_event::ActiveModel = row.clone().into();
            match change {
                "version" => changed.payload_schema_version = Set(99),
                "actor" => changed.actor_id = Set(Some("other".into())),
                "sequence" => changed.input_revision = Set(99),
                "sources" => changed.source_envelope_ids_json = Set("[\"other\"]".into()),
                "timestamp" => {
                    changed.created_at = Set(desk_agent_data_store::datetime::utc_now()
                        + desk_agent_data_store::datetime::database_interval(
                            jiff::SignedDuration::from_hours(1),
                        ))
                }
                "payload" => changed.payload_json = Set("{}".into()),
                "state" => {
                    changed.payload_json =
                        Set(row.payload_json.replace("partially_approved", "approved"))
                }
                "duplicate" => {
                    changed.id = sea_orm::ActiveValue::NotSet;
                    changed.event_id = Set("duplicate".into());
                    changed.event_seq = Set(99);
                }
                _ => unreachable!(),
            }
            if change == "duplicate" {
                changed.insert(&store.db).await.unwrap();
            } else {
                changed.update(&store.db).await.unwrap();
            }
        }
        let corrupted = state(&store).await;
        if change == "missing" {
            assert_eq!(replay(&store, &decisions).await.unwrap(), None);
        } else {
            assert!(replay(&store, &decisions).await.is_err(), "{change}");
        }
        assert!(decide(&store, &decisions, true).await.is_err(), "{change}");
        assert_eq!(state(&store).await, corrupted);
    }
}

#[tokio::test]
async fn decision_receipt_and_grants_rollback_together() {
    for table in [
        "agent_run_event",
        "agent_capability_grant",
        "agent_permission_resume",
    ] {
        let (store, decisions) = seed(
            crate::config::test_support::Database::connect("sqlite::memory:")
                .await
                .unwrap(),
        )
        .await;
        store.db.execute_unprepared(&format!("CREATE TRIGGER reject_decision BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END")).await.unwrap();
        let saved = state(&store).await;
        assert!(decide(&store, &decisions, true).await.is_err());
        assert_eq!(state(&store).await, saved);
        assert_eq!(replay(&store, &decisions).await.unwrap(), None);
        store
            .db
            .execute_unprepared("DROP TRIGGER reject_decision")
            .await
            .unwrap();
        assert!(
            decide(&store, &decisions, true)
                .await
                .unwrap()
                .newly_recorded
        );
    }
}

#[tokio::test]
async fn independent_sqlite_pools_and_reopen_keep_one_original_decision() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("permissions.db").display()
    );
    let (first, decisions) = seed(
        crate::config::test_support::Database::connect(&url)
            .await
            .unwrap(),
    )
    .await;
    let second = SignalAgentSessionStore::new(
        crate::config::test_support::Database::connect(&url)
            .await
            .unwrap(),
    );
    let (left, right) = tokio::join!(
        decide(&first, &decisions, true),
        decide(&second, &decisions, true)
    );
    assert!(left.is_ok() || right.is_ok());
    assert_eq!(
        [left, right]
            .iter()
            .filter(|result| result.as_ref().is_ok_and(|outcome| outcome.newly_recorded))
            .count(),
        1
    );
    let saved = state(&first).await;
    assert_eq!(saved.2.len(), 1);
    assert_eq!(
        saved
            .1
            .iter()
            .filter(|row| row.kind == "permission_decided")
            .count(),
        1
    );
    assert!(
        !decide(&second, &decisions, false)
            .await
            .unwrap()
            .newly_recorded
    );
    first.db.close().await.unwrap();
    second.db.close().await.unwrap();
    let reopened = SignalAgentSessionStore::new(
        crate::config::test_support::Database::connect(&url)
            .await
            .unwrap(),
    );
    assert_eq!(
        replay(&reopened, &decisions).await.unwrap(),
        Some(PermissionRequestState::PartiallyApproved)
    );
    assert!(
        !decide(&reopened, &decisions, false)
            .await
            .unwrap()
            .newly_recorded
    );
    assert_eq!(state(&reopened).await, saved);
}

#[tokio::test]
async fn conflicting_first_decisions_from_independent_pools_keep_only_the_winner() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("conflict.db").display()
    );
    let (first, decisions) = seed(
        crate::config::test_support::Database::connect(&url)
            .await
            .unwrap(),
    )
    .await;
    let second = SignalAgentSessionStore::new(
        crate::config::test_support::Database::connect(&url)
            .await
            .unwrap(),
    );
    let mut different = decisions.clone();
    if let PermissionItemDecision::Approve { ttl_seconds, .. } = &mut different[0].decision {
        *ttl_seconds = 60;
    }
    let (left, right) = tokio::join!(
        decide(&first, &decisions, true),
        decide(&second, &different, true)
    );
    assert_ne!(left.is_ok(), right.is_ok());
    let (winner, loser) = if left.is_ok() {
        (&decisions, &different)
    } else {
        (&different, &decisions)
    };
    let saved = state(&first).await;
    assert_eq!(saved.2.len(), 1);
    assert_eq!(
        saved
            .1
            .iter()
            .filter(|row| row.kind == "permission_decided")
            .count(),
        1
    );
    assert!(!decide(&second, winner, false).await.unwrap().newly_recorded);
    assert!(decide(&first, loser, true).await.is_err());
    assert_eq!(state(&first).await, saved);
}

#[tokio::test]
async fn batch_permission_decision_events_for_snapshot_match_single_reads_and_enforce_pairing() {
    let (store, decisions) = seed(
        crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap(),
    )
    .await;
    decide(&store, &decisions, true).await.unwrap();
    let row = agent_session::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let mut session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    let request_2 = PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "permission-2".into(),
        input_revision: session.input_revision,
        state: PermissionRequestState::Pending,
        items: vec![GrantRequestItem {
            command_confirmation: None,
            selected_device_target: Some(
                desk_diagnose_core::request_devices::SelectedDeviceTarget {
                    device_id: "device-1".to_owned(),
                    target_ref: "device-1".to_owned(),
                    connection_id: "host".into(),
                    readiness_revision: 1,
                },
            ),
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            item_id: "only".into(),
            provider_id: "desktop.session".into(),
            tool_name: "inspect_desktop_session".into(),
            expected_effect: CapabilityEffect::ReadDevice,
            resource_scope: vec!["target:device-1".into()],
            operation_scope: vec!["observe".into()],
            export_destinations: vec![],
            canonical_input_json: None,
            canonical_input_digest_sha256: None,
            suggested_ttl_seconds: 300,
            suggested_max_uses: 2,
            reason: "Second request".into(),
        }],
        created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        group: None,
    };
    session.add_permission_request(request_2.clone()).unwrap();
    session.last_event_seq += 1;
    let event_2 = PermissionRequestedEvent {
        approval_mode_revision: None,
        event: AgentRunEvent {
            schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
            event_id: "requested-2".into(),
            run_id: session.conversation_id.clone(),
            event_seq: session.last_event_seq,
            input_revision: session.input_revision,
            kind: AgentRunEventKind::PermissionRequested,
            correlation_id: Some("permission-2".into()),
            source_envelope_ids: vec![],
            result_envelope_ids: vec![],
            created_at: request_2.created_at.clone(),
        },
        request: request_2,
    };
    store
        .save_permission_request(&mut session, &event_2)
        .await
        .unwrap();
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let inventory = [CapabilityAvailability {
        provider_id: "desktop.session".into(),
        capability_id: "desktop.session.inspect".into(),
        tool_name: "inspect_desktop_session".into(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    store
        .decide_permission_request_with_expected_request(
            PermissionDecisionSubject {
                conversation_id: &session.conversation_id,
                actor_id: &session.actor_id,
                device_id: &session.device_id,
            },
            "permission-2",
            vec![PermissionDecisionItem {
                item_id: "only".into(),
                decision: PermissionItemDecision::Deny,
            }],
            PermissionGrantIssuanceContext {
                surface: ProductSurface::OssPersonalOwner,
                registry: &registry,
                inventory: &inventory,
                readiness_revision: 1,
                now_unix_ms: 1_000,
                implicit_fresh_object_refs: &[],
            },
            &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            None,
            None,
        )
        .await
        .unwrap();

    let snapshot = store
        .read_agent_snapshot_for_subject(
            &session.conversation_id,
            &session.actor_id,
            &session.device_id,
        )
        .await
        .unwrap()
        .unwrap();
    let subject = PermissionDecisionSubject {
        conversation_id: &session.conversation_id,
        actor_id: &session.actor_id,
        device_id: &session.device_id,
    };

    assert!(
        store
            .permission_decision_events_for_snapshot(
                subject,
                snapshot.session.last_event_seq,
                snapshot.session.input_revision,
                &[],
            )
            .await
            .unwrap()
            .is_empty()
    );

    let batch = store
        .permission_decision_events_for_snapshot(
            subject,
            snapshot.session.last_event_seq,
            snapshot.session.input_revision,
            &["permission-1", "permission-2", "permission-1", "missing-id"],
        )
        .await
        .unwrap();
    assert_eq!(batch.len(), 2);
    assert_eq!(
        batch.get("permission-1"),
        store
            .permission_decision_event(subject, "permission-1")
            .await
            .unwrap()
            .as_ref()
    );
    assert_eq!(
        batch.get("permission-2"),
        store
            .permission_decision_event(subject, "permission-2")
            .await
            .unwrap()
            .as_ref()
    );

    // Duplicate correlation/kind rows must be rejected instead of silently overwritten.
    let dup_row = agent_run_event::Entity::find()
        .filter(agent_run_event::Column::RunId.eq(&session.conversation_id))
        .filter(agent_run_event::Column::CorrelationId.eq("permission-1"))
        .filter(agent_run_event::Column::Kind.eq(AgentRunEventKind::PermissionDecided.as_str()))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let mut dup_insert: agent_run_event::ActiveModel = dup_row.into();
    dup_insert.id = sea_orm::ActiveValue::NotSet;
    dup_insert.event_id = sea_orm::ActiveValue::Set("dup-permission-1-decision".into());
    dup_insert.event_seq = sea_orm::ActiveValue::Set(99);
    dup_insert.insert(&store.db).await.unwrap();
    assert!(
        store
            .permission_decision_events_for_snapshot(
                subject,
                snapshot.session.last_event_seq,
                snapshot.session.input_revision,
                &["permission-1"],
            )
            .await
            .is_err()
    );

    // Deleting the paired PermissionRequested event row must make the batch read fail cleanly.
    agent_run_event::Entity::delete_many()
        .filter(agent_run_event::Column::RunId.eq(&session.conversation_id))
        .filter(agent_run_event::Column::CorrelationId.eq("permission-2"))
        .filter(agent_run_event::Column::Kind.eq(AgentRunEventKind::PermissionRequested.as_str()))
        .exec(&store.db)
        .await
        .unwrap();
    assert!(
        store
            .permission_decision_events_for_snapshot(
                subject,
                snapshot.session.last_event_seq,
                snapshot.session.input_revision,
                &["permission-1", "permission-2"],
            )
            .await
            .is_err()
    );
}
