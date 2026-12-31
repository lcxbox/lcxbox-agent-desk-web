//! The preparation transaction issues a command call's own exemption grant.
use super::*;
use desk_agent_protocol::exec::ApprovalExemption;
use desk_diagnose_core::chat::{ChatMessage, ToolCallRef};

const CANONICAL: &str =
    r#"{"command":"docker ps","schema_version":2,"shell":"bash","timeout_ms":10000}"#;

fn confirmation() -> desk_diagnose_core::command_confirmation::CommandConfirmation {
    let mut policy = desk_diagnose_core::command_confirmation::test_policy();
    policy.actor_id = "actor-1".into();
    policy.target_device_id = "device-1".into();
    policy.directory_grants =
        desk_diagnose_core::file_scope::TrustedDirectoryGrants::for_test("device-1", vec![]);
    policy.prepare(CANONICAL, 1).unwrap()
}

/// A session whose message `m1` issued command call `c1`, optionally with
/// that call's exemption record.
async fn insert_command_session(db: &DatabaseConnection, recorded: bool) {
    let mut session = PersistedAgentSession::new(
        "run-1",
        "actor-1",
        "device-1",
        7,
        AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: None,
        },
        "1970-01-01T00:00:00.100Z",
    );
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.conversation.push(ChatMessage::agent_tool_calls(
        "m1",
        "",
        vec![ToolCallRef {
            id: "c1".into(),
            name: "command_run".into(),
            arguments_json: CANONICAL.into(),
        }],
    ));
    if recorded {
        session.record_command_exemption("c1", ApprovalExemption::CommandTemplate, &confirmation());
    }
    agent_session::ActiveModel {
        conversation_id: Set("run-1".into()),
        actor_id: Set("actor-1".into()),
        device_id: Set("device-1".into()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(1),
        lease_token: Set(0),
        lease_deadline: Set(None),
        created_at: Set(timestamp(100).unwrap()),
        updated_at: Set(timestamp(100).unwrap()),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
}

fn command_request<'a>(
    call_id: &'a str,
    grant_id: &'a str,
    digest: &'a str,
    resources: &'a [String],
    operations: &'a [String],
) -> PrepareCapabilityCall<'a> {
    PrepareCapabilityCall {
        proposal: None,
        source: desk_diagnose_core::file_model_input::CallAuthority::Grant(grant_id.into()),
        call_id,
        turn_id: "turn-1",
        input_revision: 1,
        input_watermark: 1,
        generation: 1,
        canonical_input_json: CANONICAL,
        call: CapabilityGrantCall {
            actor_id: "actor-1",
            run_id: "run-1",
            input_revision: 1,
            surface: ProductSurface::OssPersonalOwner,
            target_device_id: "device-1",
            target_session_id: None,
            provider_id: "command.exec",
            capability_id: "system.command.exec",
            tool_name: "command_run",
            tool_schema_version: 1,
            effect: CapabilityEffect::RunCommand,
            risk_tier: CapabilityRiskTier::R3,
            resource_scope: resources,
            operation_scope: operations,
            export_destinations: &[],
            envelope_ids: &[],
            canonical_input_digest_sha256: digest,
            byte_count: CANONICAL.len() as u64,
            item_count: 1,
            policy_revision: 7,
            readiness_revision: 9,
            now_unix_ms: 500,
        },
        exemption: Some(ApprovalExemption::CommandTemplate),
        window_digest: None,
    }
}

async fn counts(db: &DatabaseConnection) -> (u64, u64, u64) {
    (
        agent_capability_grant::Entity::find()
            .count(db)
            .await
            .unwrap(),
        agent_grant_reservation::Entity::find()
            .count(db)
            .await
            .unwrap(),
        agent_action_item::Entity::find().count(db).await.unwrap(),
    )
}

#[tokio::test]
async fn a_recorded_call_issues_its_own_grant_once_and_replays_it() {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    insert_command_session(&db, true).await;
    let store = SignalCapabilityGrantStore::new(db.clone());
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let confirmation = confirmation();
    let digest = confirmation.canonical_input_digest_sha256.clone();
    let resources = confirmation.resource_scope().unwrap();
    let operations = vec!["command_run".to_string()];
    let call_id = desk_diagnose_core::native_ids::background_action("run-1", "turn-1", "c1");
    let grant_id = exemption_grant::identity("run-1", &call_id);
    let request = || command_request(&call_id, &grant_id, &digest, &resources, &operations);

    let CapabilityPreparation::Ready(first) =
        store.prepare_outcome(request(), &registry).await.unwrap()
    else {
        panic!("the exempt call is prepared")
    };
    assert!(!first.idempotent_replay);
    let rows = agent_capability_grant::Entity::find()
        .all(&db)
        .await
        .unwrap();
    let [row] = rows.as_slice() else {
        panic!("one grant for the call")
    };
    assert_eq!(row.grant_id, grant_id);
    assert_eq!(row.remaining_uses, 0);
    let grant = decode_grant(row).unwrap();
    assert_eq!(
        grant.issued_by,
        CapabilityGrantIssuer::ApprovalExemption(ApprovalExemption::CommandTemplate)
    );
    assert_eq!(grant.use_policy, CapabilityGrantUsePolicy::OneShotExact);
    assert_eq!(grant.limits.max_calls, 1);

    // A replay reuses the reservation and issues nothing new.
    let CapabilityPreparation::Ready(replay) =
        store.prepare_outcome(request(), &registry).await.unwrap()
    else {
        panic!("the replay is ready")
    };
    assert!(replay.idempotent_replay);
    assert_eq!(replay.work_id, first.work_id);
    assert_eq!(counts(&db).await, (1, 1, 1));
    assert_eq!(
        store.prepared_grant_id(&call_id).await.unwrap().as_deref(),
        Some(grant_id.as_str())
    );

    // Another call with the same input cannot use the spent grant, and a
    // generic scan never offers it.
    let other_call = desk_diagnose_core::native_ids::background_action("run-1", "turn-1", "c2");
    let mut borrowed = command_request(&other_call, &grant_id, &digest, &resources, &operations);
    borrowed.exemption = None;
    assert!(store.prepare_outcome(borrowed, &registry).await.is_err());
    let candidates = store
        .list_for_subject("run-1", "actor-1", "device-1")
        .await
        .unwrap();
    assert!(matches!(
        desk_diagnose_core::capability_grant::select_grant(
            &candidates,
            &request().call,
            desk_diagnose_core::session::TriggerOrigin::User,
        ),
        desk_diagnose_core::capability_grant::GrantSelection::Required { .. }
    ));
    assert_eq!(counts(&db).await, (1, 1, 1));
}

#[tokio::test]
async fn a_call_without_its_record_or_own_id_gets_no_grant() {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    insert_command_session(&db, false).await;
    let store = SignalCapabilityGrantStore::new(db.clone());
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let confirmation = confirmation();
    let digest = confirmation.canonical_input_digest_sha256.clone();
    let resources = confirmation.resource_scope().unwrap();
    let operations = vec!["command_run".to_string()];
    let call_id = desk_diagnose_core::native_ids::background_action("run-1", "turn-1", "c1");
    let grant_id = exemption_grant::identity("run-1", &call_id);
    assert!(
        store
            .prepare_outcome(
                command_request(&call_id, &grant_id, &digest, &resources, &operations),
                &registry
            )
            .await
            .is_err()
    );
    assert_eq!(counts(&db).await, (0, 0, 0));
    // With the record, a grant id that is not the call's own is refused.
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    insert_command_session(&db, true).await;
    let store = SignalCapabilityGrantStore::new(db.clone());
    assert!(
        store
            .prepare_outcome(
                command_request(&call_id, "grant-1", &digest, &resources, &operations),
                &registry
            )
            .await
            .is_err()
    );
    assert_eq!(counts(&db).await, (0, 0, 0));
}

/// Who issued the selected-device exempt call.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Source {
    Owner,
    ScheduledContinuation,
    Subagent,
    /// A subagent working for an issue subscription whose admission is no
    /// longer current.
    UnadmittedIssue,
}

/// A selected-device session with call `c1` prepared under its exemption
/// grant, as the OSS host leaves it right after the preparation commit.
struct Selected {
    db: DatabaseConnection,
    store: SignalCapabilityGrantStore,
    held: desk_diagnose_core::action_turn_fence::AgentTurnFence,
    turn_id: String,
    input_revision: u64,
    input_watermark: u64,
    call_id: String,
    grant_id: String,
    digest: String,
    resources: Vec<String>,
    operations: Vec<String>,
}

impl Selected {
    fn request(&self) -> PrepareCapabilityCall<'_> {
        let mut request = command_request(
            &self.call_id,
            &self.grant_id,
            &self.digest,
            &self.resources,
            &self.operations,
        );
        request.call.actor_id = "1";
        request.call.now_unix_ms = now_ms();
        request.call.input_revision = self.input_revision;
        request.turn_id = &self.turn_id;
        request.input_revision = self.input_revision;
        request.input_watermark = self.input_watermark;
        request
    }

    async fn intent(&self) -> Result<DispatchIntentResult, DbErr> {
        self.store
            .record_dispatch_intent_for_target(self.request(), Some(&self.held))
            .await
    }

    async fn validate_send(&self, dispatch_id: &str) -> Result<CapabilityGrant, DbErr> {
        self.store
            .validate_claimed_dispatch_for_target(dispatch_id, self.request(), Some(&self.held))
            .await
    }

    async fn outbox_rows(&self) -> u64 {
        agent_capability_dispatch_outbox::Entity::find()
            .count(&self.db)
            .await
            .unwrap()
    }

    async fn revoke_device(&self) {
        crate::entity::device_code::Entity::delete_many()
            .filter(crate::entity::device_code::Column::ClientId.eq("device-1"))
            .exec(&self.db)
            .await
            .unwrap();
    }

    async fn end_subtask(&self) {
        use desk_agent_data_store::entity::agent_subagent;
        agent_subagent::Entity::update_many()
            .col_expr(
                agent_subagent::Column::DeletedAtMs,
                Expr::value(Some(now_ms() as i64)),
            )
            .exec(&self.db)
            .await
            .unwrap();
    }
}

/// A well-formed issue work source; nothing in the store admits it.
fn issue_source() -> desk_diagnose_core::issue_authority::IssueWorkSource {
    use desk_diagnose_core::native_ids::{Kind, stable};
    desk_diagnose_core::issue_authority::IssueWorkSource {
        reference: desk_diagnose_core::issue_authority::IssueSourceRef {
            authorization_id: stable(Kind::IssueAdmission, &"admission"),
            subscription_revision: 1,
            tool_ref: "issue".into(),
        },
        subscription_id: stable(Kind::IssueSubscription, &"subscription"),
        work_id: stable(Kind::IssueWork, &"work"),
        request_id: stable(Kind::AgentMainRequest, &"request"),
        workbench_id: "workbench".into(),
        work_kind: desk_diagnose_core::issue_authority::IssueWorkKind::DeviceInvestigation,
    }
}

fn now_ms() -> u64 {
    u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap()
}

fn selected_session(conversation_id: &str) -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        conversation_id,
        "1",
        "",
        desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: None,
        },
        "1970-01-01T00:00:00.100Z",
    );
    session.surface = desk_diagnose_core::session::AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.focus_epoch.input_revision = 1;
    session.capability_disclosure.focus_input_revision = 1;
    session
        .bind_agent_request_targets(vec!["device-1".into()])
        .unwrap();
    session
}

async fn insert_row(db: &DatabaseConnection, session: &PersistedAgentSession) {
    agent_session::ActiveModel {
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set("1".into()),
        device_id: Set(String::new()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(session.version),
        lease_token: Set(i64::try_from(session.lease_token).unwrap()),
        lease_deadline: Set(Some(
            desk_agent_data_store::datetime::utc_now()
                + desk_agent_data_store::datetime::database_interval(
                    jiff::SignedDuration::from_mins(5),
                ),
        )),
        created_at: Set(timestamp(100).unwrap()),
        updated_at: Set(timestamp(100).unwrap()),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
}

async fn selected(db: DatabaseConnection, source: Source) -> Selected {
    let selected = unprepared(db, source).await;
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    assert!(matches!(
        selected
            .store
            .prepare_outcome(selected.request(), &registry)
            .await
            .unwrap(),
        CapabilityPreparation::Ready(_)
    ));
    selected
}

async fn unprepared(db: DatabaseConnection, source: Source) -> Selected {
    let mut session = selected_session("run-1");
    session.turn_state = desk_diagnose_core::session::TurnState::AwaitingApproval;
    session.current_turn_id = Some("turn-1".into());
    session.lease_token = 1;
    if matches!(source, Source::Subagent | Source::UnadmittedIssue) {
        use desk_agent_data_store::entity::agent_subagent;
        // The main conversation holds the device the subagent follows.
        insert_row(&db, &selected_session("run-root")).await;
        session.agent_role = desk_diagnose_core::subagent::AgentRole::SubAgent {
            identity: Box::new(desk_diagnose_core::subagent::SubAgentIdentity {
                subagent_id: "subagent-1".into(),
                root_conversation_id: "run-root".into(),
                workbench_id: None,
                issue_source: (source == Source::UnadmittedIssue).then(|| Box::new(issue_source())),
            }),
        };
        agent_subagent::ActiveModel {
            subagent_id: Set("subagent-1".into()),
            actor_id: Set("1".into()),
            device_id: Set(String::new()),
            root_conversation_id: Set("run-root".into()),
            child_conversation_id: Set("run-1".into()),
            origin_key: Set("origin-1".into()),
            name: Set("investigator".into()),
            instructions: Set("Inspect the containers".into()),
            creation_label_json: Set("{}".into()),
            device_refs_json: Set(None),
            activation: Set(1),
            activation_model_calls: Set(0),
            activation_tool_calls: Set(0),
            model_calls_used: Set(0),
            tool_calls_used: Set(0),
            ended_seq: Set(0),
            deleted_at_ms: Set(None),
            version: Set(1),
            created_at: Set(100),
            updated_at: Set(100),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
    let arguments = serde_json::json!({
        "target_ref": "device-1", "shell": "bash", "command": "docker ps", "timeout_ms": 10000
    })
    .to_string();
    let proposal = ChatMessage::agent_tool_calls(
        "m1",
        "",
        vec![ToolCallRef {
            id: "c1".into(),
            name: "command_run".into(),
            arguments_json: arguments,
        }],
    );
    let confirmation = {
        let mut confirmation = confirmation();
        confirmation.actor_id = "1".into();
        confirmation
    };
    if source == Source::ScheduledContinuation {
        use super::computer_binding::scheduled_recovery::integration;
        use desk_diagnose_core::seam::SessionSeam;
        // A conversation-resume run claims the owner's conversation and
        // continues it under its live schedule binding.
        let user = desk_diagnose_core::model_message_labels::model_bound_user_message(
            "input-1".into(),
            "list the containers".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "model-1".into(),
                connection_revision: 1,
                model_id: "test".into(),
                profile_revision: 1,
            },
        )
        .unwrap();
        session = integration::owner_session(&db, user).await;
        session.conversation.push(proposal);
        integration::claim_original(&db, &mut session).await;
        assert_eq!(
            session.trigger_origin,
            desk_diagnose_core::session::TriggerOrigin::ScheduledContinuation
        );
        session.turn_state = desk_diagnose_core::session::TurnState::AwaitingApproval;
        session.record_command_exemption("c1", ApprovalExemption::CommandTemplate, &confirmation);
        crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .save(&mut session)
            .await
            .unwrap();
    } else {
        session.conversation.push(proposal);
        session.record_command_exemption("c1", ApprovalExemption::CommandTemplate, &confirmation);
        insert_row(&db, &session).await;
    }
    let turn_id = session.current_turn_id.clone().unwrap();
    crate::device_code_store::get_or_create(&db, "device-1")
        .await
        .unwrap();
    let call_id = desk_diagnose_core::native_ids::background_action("run-1", &turn_id, "c1");
    Selected {
        store: SignalCapabilityGrantStore::new(db.clone()),
        db,
        turn_id,
        input_revision: session.input_revision,
        input_watermark: session.latest_input_seq,
        held: desk_diagnose_core::action_turn_fence::AgentTurnFence::for_device(
            &session, "device-1",
        )
        .unwrap()
        .unwrap(),
        grant_id: exemption_grant::identity("run-1", &call_id),
        call_id,
        digest: confirmation.canonical_input_digest_sha256.clone(),
        resources: confirmation.resource_scope().unwrap(),
        operations: vec!["command_run".into()],
    }
}

async fn memory_db() -> DatabaseConnection {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    db
}

#[tokio::test]
async fn owner_continuation_and_subagent_calls_dispatch_under_their_exemption_grant() {
    for source in [
        Source::Owner,
        Source::ScheduledContinuation,
        Source::Subagent,
    ] {
        let selected = selected(memory_db().await, source).await;
        let DispatchIntentResult::Recorded { dispatch_id, .. } = selected.intent().await.unwrap()
        else {
            panic!("{source:?}: the intent is recorded")
        };
        assert!(matches!(
            selected
                .store
                .claim_dispatch(&dispatch_id, now_ms())
                .await
                .unwrap(),
            DispatchClaimResult::Claimed(_)
        ));
        let grant = selected.validate_send(&dispatch_id).await.unwrap();
        assert_eq!(
            grant.issued_by,
            CapabilityGrantIssuer::ApprovalExemption(ApprovalExemption::CommandTemplate),
            "{source:?}"
        );
        assert_eq!(grant.grant_id, selected.grant_id);
        // No approval request exists for the call; only its own grant.
        assert_eq!(
            agent_capability_grant::Entity::find()
                .count(&selected.db)
                .await
                .unwrap(),
            1
        );
    }
}

#[tokio::test]
async fn a_revoked_device_or_source_after_preparation_blocks_dispatch() {
    // Before the intent: nothing reaches the outbox.
    for (source, revoke) in [
        (Source::Owner, "device"),
        (Source::Subagent, "device"),
        (Source::Subagent, "subtask"),
        // The issue work's admission is gone (here: never stored).
        (Source::UnadmittedIssue, "issue"),
    ] {
        let selected = selected(memory_db().await, source).await;
        match revoke {
            "device" => selected.revoke_device().await,
            "subtask" => selected.end_subtask().await,
            _ => {}
        }
        assert!(
            selected.intent().await.is_err(),
            "{source:?} {revoke}: the intent must be refused"
        );
        assert_eq!(selected.outbox_rows().await, 0, "{source:?} {revoke}");
    }
    // After the send claim: the pre-send check refuses, so the host sends
    // nothing to the device.
    for (source, revoke) in [(Source::Owner, "device"), (Source::Subagent, "subtask")] {
        let selected = selected(memory_db().await, source).await;
        let DispatchIntentResult::Recorded { dispatch_id, .. } = selected.intent().await.unwrap()
        else {
            panic!("the intent is recorded")
        };
        assert!(matches!(
            selected
                .store
                .claim_dispatch(&dispatch_id, now_ms())
                .await
                .unwrap(),
            DispatchClaimResult::Claimed(_)
        ));
        match revoke {
            "device" => selected.revoke_device().await,
            _ => selected.end_subtask().await,
        }
        assert!(
            selected.validate_send(&dispatch_id).await.is_err(),
            "{source:?} {revoke}: the send must be refused"
        );
    }
}

#[tokio::test]
async fn an_exempt_call_reopens_after_each_commit_like_an_approved_call() {
    let directory = tempfile::tempdir().unwrap();
    for phase in ["after_prepare", "after_intent"] {
        let path = directory.path().join(format!("exempt-{phase}.db"));
        let db = crate::config::test_support::Database::connect(format!(
            "sqlite://{}?mode=rwc",
            path.display()
        ))
        .await
        .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let first = selected(db.clone(), Source::Owner).await;
        if phase == "after_intent" {
            assert!(matches!(
                first.intent().await.unwrap(),
                DispatchIntentResult::Recorded { .. }
            ));
        }
        db.close().await.unwrap();

        let reopened = crate::config::test_support::Database::connect(format!(
            "sqlite://{}?mode=rw",
            path.display()
        ))
        .await
        .unwrap();
        let selected = Selected {
            db: reopened.clone(),
            store: SignalCapabilityGrantStore::new(reopened.clone()),
            ..first
        };
        let grant = agent_capability_grant::Entity::find()
            .one(&reopened)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grant.remaining_uses, 0);
        let reservation = agent_grant_reservation::Entity::find()
            .one(&reopened)
            .await
            .unwrap()
            .unwrap();
        let work = agent_action_item::Entity::find_by_id(reservation.work_id)
            .one(&reopened)
            .await
            .unwrap()
            .unwrap();
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
        let mut sends = 0;
        if phase == "after_prepare" {
            assert_eq!(reservation.state, RESERVATION_STATUS_RESERVED);
            assert_eq!(work.status, CAPABILITY_WORK_PREPARED);
            assert_eq!(selected.outbox_rows().await, 0);
            // The replay reuses the reservation, then dispatches once.
            let CapabilityPreparation::Ready(replay) = selected
                .store
                .prepare_outcome(selected.request(), &registry)
                .await
                .unwrap()
            else {
                panic!("the replay is ready")
            };
            assert!(replay.idempotent_replay);
            let DispatchIntentResult::Recorded { dispatch_id, .. } =
                selected.intent().await.unwrap()
            else {
                panic!("the intent is recorded")
            };
            for _ in 0..2 {
                if matches!(
                    selected.store.claim_dispatch(&dispatch_id, now_ms()).await,
                    Ok(DispatchClaimResult::Claimed(_))
                ) {
                    sends += 1;
                }
            }
        } else {
            assert_eq!(reservation.state, RESERVATION_STATUS_COMMITTED);
            assert_eq!(work.status, CAPABILITY_WORK_INTENT_RECORDED);
            let outbox = agent_capability_dispatch_outbox::Entity::find()
                .one(&reopened)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(outbox.state, DISPATCH_OUTBOX_PENDING);
            // Restart recovery never retries a committed intent.
            assert_eq!(
                selected
                    .store
                    .recover_unfinished_dispatches_after_restart(now_ms())
                    .await
                    .unwrap(),
                1
            );
            let outbox = agent_capability_dispatch_outbox::Entity::find()
                .one(&reopened)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(outbox.state, DISPATCH_OUTBOX_OUTCOME_UNKNOWN);
            assert!(matches!(
                selected
                    .store
                    .claim_dispatch(&outbox.dispatch_id, now_ms())
                    .await
                    .unwrap(),
                DispatchClaimResult::OutcomeUnknown { .. }
            ));
        }
        assert!(sends <= 1, "{phase}: sent {sends} times");
        assert_eq!(
            agent_capability_grant::Entity::find()
                .count(&reopened)
                .await
                .unwrap(),
            1
        );
        reopened.close().await.unwrap();
    }
}

#[tokio::test]
async fn command_template_exemption_respects_collaboration_execution_scope() {
    use desk_agent_protocol::desktop_assistance::CollaborationExecutionScope;

    let confirmation = confirmation();
    let resources = confirmation.resource_scope().unwrap();
    let operations = vec!["command_run".to_string()];
    let call_id = desk_diagnose_core::native_ids::background_action("run-1", "turn-1", "c1");
    let grant_id = exemption_grant::identity("run-1", &call_id);

    for (scope, should_succeed) in [
        (CollaborationExecutionScope::ExplainOnly, false),
        (CollaborationExecutionScope::Executable, true),
    ] {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();

        let mut session = PersistedAgentSession::new(
            "run-1",
            "actor-1",
            "device-1",
            7,
            AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            "1970-01-01T00:00:00.100Z",
        );
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session.collaboration_root = Some(desk_diagnose_core::session::CollaborationRootMeta {
            device_id: "device-1".into(),
            execution_scope: scope,
            mode_revision: 1,
            start_generation: 1,
            confirmed_no_review_id: None,
        });
        session.conversation.push(ChatMessage::agent_tool_calls(
            "m1",
            "",
            vec![ToolCallRef {
                id: "c1".into(),
                name: "command_run".into(),
                arguments_json: CANONICAL.into(),
            }],
        ));
        session.record_command_exemption("c1", ApprovalExemption::CommandTemplate, &confirmation);
        agent_session::ActiveModel {
            conversation_id: Set("run-1".into()),
            actor_id: Set("actor-1".into()),
            device_id: Set("device-1".into()),
            state_json: Set(session.encode_json_for_storage().unwrap()),
            version: Set(1),
            lease_token: Set(0),
            lease_deadline: Set(None),
            created_at: Set(timestamp(100).unwrap()),
            updated_at: Set(timestamp(100).unwrap()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let store = SignalCapabilityGrantStore::new(db.clone());
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
        let request = command_request(
            &call_id,
            &grant_id,
            &confirmation.canonical_input_digest_sha256,
            &resources,
            &operations,
        );
        let result = store.prepare_outcome(request, &registry).await;
        if should_succeed {
            assert!(
                matches!(result, Ok(CapabilityPreparation::Ready(_))),
                "Executable collaboration session should allow template exemption"
            );
            assert_eq!(counts(&db).await, (1, 1, 1));
        } else {
            assert!(
                result.is_err(),
                "ExplainOnly collaboration session must reject template exemption"
            );
            assert_eq!(counts(&db).await, (0, 0, 0));
        }
    }
}
