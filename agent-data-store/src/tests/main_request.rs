use super::*;
use crate::main_request::{self as queue, FrozenRequestInput};
use desk_agent_protocol::ai_agent::{AiAgentAsk, MainRequestFailure, MainRequestState};
use desk_diagnose_core::input_read_context::ReadContextSelection;

mod activation;

fn input(message_id: &str, text: &str) -> FrozenRequestInput {
    FrozenRequestInput {
        issue_source: None,
        collaboration: None,
        ask: AiAgentAsk {
            question: text.into(),
            client_message_id: message_id.into(),
            client_timezone: "UTC".into(),
            conversation_id: Some("intent".into()),
            ..Default::default()
        },
        device_id: String::new(),
        targets: Vec::new(),
        reads: ReadContextSelection {
            external_issues: Vec::new(),
            external_issue_sources: Vec::new(),
            tool_names: Vec::new(),
            expires_at: None,
            terminal_outputs: Vec::new(),
            object_attachments: Vec::new(),
            live_targets: Vec::new(),
        },
        destination: destination("model"),
    }
}

#[tokio::test]
async fn terminal_adjustments_recover_each_snapshot_without_changing_the_receipts() {
    use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
    let TestStore { db } = setup().await;
    let mut session = steering_session();
    session.device_id = "device".into();
    let target = session.steer_target().unwrap();
    let mut expected = ReadContextSelection::default();
    for id in ["first", "second", "without"] {
        let mut member = input(id, id);
        member.device_id = "device".into();
        if id != "without" {
            let reference = ObjectRef {
                token: format!("ref-{id}"),
                snapshot_id: "worker".into(),
                object_kind: ObjectKind::TerminalOutput,
            };
            member
                .reads
                .select_terminal(
                    &reference,
                    id,
                    "root",
                    "owner",
                    "device",
                    &member.destination,
                    1000,
                )
                .unwrap();
            member.ask.terminal_output_ref = Some(reference);
            assert!(!member.authorization_expired(1001));
            assert!(!member.authorization_expired(1_893_456_000_000));
            // ObjectRef no longer carries expires_at (lifetime is bound to the
            // object itself); authorization expires only when reads.expires_at passes.
            assert!(!member.authorization_expired(1_893_456_000_000 + 55 * 60 * 1000));
            let previous_expiry = member
                .reads
                .expires_at
                .replace("2030-01-01T00:00:00Z".into());
            assert!(member.authorization_expired(1_893_456_000_000 + 55 * 60 * 1000));
            member.reads.expires_at = previous_expiry;
            expected.include_terminal_outputs(member.reads.terminal_outputs.clone());
        }
        let txn = db.begin().await.unwrap();
        let row = queue::enqueue(&txn, "owner", "root", &member, None, 32, 1001)
            .await
            .unwrap();
        let holder = queue::queued_terminal_selection(&txn, "owner", "root", &row.request_id).await;
        if let Some(selected) = member.reads.terminal_outputs.first() {
            let (device, release) = holder.unwrap();
            assert_eq!(device, "device");
            assert_eq!(release.selection_id(), selected.attachment_id);
        } else {
            assert!(holder.is_none());
        }
        session
            .accept_adjustment(&target, &row.request_id, id)
            .unwrap();
        session.input_revision += 1;
        assert!(
            queue::steering::activate(&txn, &row, &session, &target, 1002)
                .await
                .unwrap()
        );
        txn.commit().await.unwrap();
        let activation = queue::OwnerQueueTurn::Activate {
            request_id: row.request_id.clone(),
            conversation_id: "root".into(),
            execution_conversation_id: "root".into(),
            destination: member.destination.clone(),
            issue_source: None,
            progress: None,
        };
        let reads = queue::frozen_read_selection(
            &db,
            Some(&activation),
            "owner",
            "root",
            "device",
            &member.ask,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reads, expected);
        assert_eq!(reads.for_message(id), member.reads);
        let mut changed = member.ask.clone();
        if let Some(reference) = &mut changed.terminal_output_ref {
            reference.token.push('x');
            assert!(
                queue::replay(&db, "owner", "root", &changed, "device")
                    .await
                    .is_err()
            );
        }
    }
}

#[tokio::test]
async fn queued_issue_access_keeps_its_original_native_target_after_activation() {
    use desk_agent_protocol::external_tools::IssueSelection;
    use desk_diagnose_core::external_tools::{IssueAccess, IssueTarget};
    let TestStore { db } = setup().await;
    let mut original = input("issue-message", "Investigate the selected issue");
    original.ask.selected_issues.push(IssueSelection {
        connection_ref: "forge".into(),
        owner: "org".into(),
        repository: "project".into(),
        issue_number: 4,
    });
    original.reads.external_issues.push(IssueAccess {
        connection_ref: "forge".into(),
        target: IssueTarget {
            platform: desk_agent_protocol::external_tools::IssuePlatform::Gitea,
            instance: "https://forge.test/".into(),
            account_id: 3,
            repository_id: 42,
            owner: "org".into(),
            repository: "project".into(),
            issue_number: 4,
            issue_id: 82,
            private: true,
            internal: false,
        },
    });
    original.reads.external_issue_sources.push(
        desk_diagnose_core::issue_authority::IssueSourceRef {
            authorization_id: desk_diagnose_core::native_ids::stable(
                desk_diagnose_core::native_ids::Kind::IssueAdmission,
                &"accepted-source",
            ),
            subscription_revision: 3,
            tool_ref: original.reads.external_issues[0].tool_ref(),
        },
    );
    let txn = db.begin().await.unwrap();
    let queued = queue::enqueue(&txn, "owner", "root", &original, None, 32, 100)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    original.reads.external_issues[0].target.issue_id = 999;
    let restored = queue::first_pending(&db, "owner", "root")
        .await
        .unwrap()
        .unwrap();
    let frozen = FrozenRequestInput::decode(&restored).unwrap();
    assert_eq!(frozen.reads.external_issues[0].target.issue_id, 82);
    assert!(frozen.reads.external_issues[0].matches_selection(&frozen.ask.selected_issues[0]));
    let txn = db.begin().await.unwrap();
    assert!(queue::activate(&txn, &queued, 1, 101).await.unwrap());
    txn.commit().await.unwrap();
    let activated = queue::load(&db, "owner", "root", &queued.request_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(FrozenRequestInput::decode(&activated).unwrap(), frozen);
    let activation = queue::OwnerQueueTurn::Activate {
        request_id: queued.request_id.clone(),
        conversation_id: "root".into(),
        execution_conversation_id: "root".into(),
        destination: frozen.destination.clone(),
        issue_source: None,
        progress: None,
    };
    let selected =
        queue::frozen_read_selection(&db, Some(&activation), "owner", "root", "", &original.ask)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(selected, frozen.reads);
    let mut changed = original.ask.clone();
    changed.selected_issues[0].issue_number = 5;
    assert!(
        queue::frozen_read_selection(&db, Some(&activation), "owner", "root", "", &changed)
            .await
            .is_err()
    );
    let retry = queue::OwnerQueueTurn::Submit {
        ask: Box::new(original.ask.clone()),
        reply_connection_id: "browser".into(),
    };
    assert_eq!(
        queue::frozen_read_selection(&db, Some(&retry), "owner", "root", "", &original.ask)
            .await
            .unwrap(),
        Some(selected)
    );
    queue::retire_superseded(&db, &activated, 102)
        .await
        .unwrap();
    assert_eq!(
        queue::frozen_read_selection(&db, Some(&retry), "owner", "root", "", &original.ask)
            .await
            .unwrap(),
        Some(ReadContextSelection::default())
    );
}

#[test]
fn a_subagent_wait_retains_the_original_slot() {
    use desk_diagnose_core::subagent::wait::{SubAgentWait, WaitTarget};
    let mut session = desk_diagnose_core::session::PersistedAgentSession::new(
        "root",
        "owner",
        "",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-08-25T00:00:00Z",
    );
    session.input_revision = 1;
    assert!(!queue::holds_input_slot(&session));
    session.subagent_wait = Some(SubAgentWait {
        wait_id: "wait".into(),
        tool_call_id: "call".into(),
        result_message_id: "result".into(),
        target: WaitTarget::Updates {
            task_ids: vec!["task".into()],
        },
    });
    assert!(queue::holds_input_slot(&session));
    session.subagent_wait = None;
    assert!(!queue::holds_input_slot(&session));
    // A call waiting for approval, then released to run, keeps input queued.
    session.conversation.push(
        desk_diagnose_core::chat::ChatMessage::agent_tool_calls_with_replay(
            "assistant",
            "",
            vec![desk_diagnose_core::chat::ToolCallRef {
                id: "call".into(),
                name: "file_read_text".into(),
                arguments_json: "{}".into(),
            }],
            desk_diagnose_core::replay::ReplayDisposition::legacy_unknown(),
        ),
    );
    session.pause_for_permission(desk_diagnose_core::session::AwaitingPermission {
        tool_call_id: "call".into(),
        request_id: "request".into(),
        ..Default::default()
    });
    assert!(queue::holds_input_slot(&session));
    session.released_permission_call = session.awaiting_permission.take();
    assert!(queue::holds_input_slot(&session));
    // Once the released call has a result (recovery or settlement closed it),
    // the stale release no longer holds input back.
    session
        .conversation
        .push(desk_diagnose_core::chat::ChatMessage::tool_result(
            "result", "call", "closed",
        ));
    assert!(!queue::holds_input_slot(&session));
    session.released_permission_call = None;
    assert!(!queue::holds_input_slot(&session));
}

#[tokio::test]
async fn coordination_preserves_native_fences_and_defers_omissions_independently() {
    use desk_diagnose_core::{
        chat::{ModelTurn, StopReason},
        session::{AgentSessionSurface, PersistedAgentSession},
    };
    let TestStore { db } = setup().await;
    let now = jiff::Timestamp::now().as_millisecond();
    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = PersistedAgentSession::new("root", "owner", "", 1, scope.clone(), "now");
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 4;
    session.focus_epoch.input_revision = 4;
    let txn = db.begin().await.unwrap();
    let b = queue::enqueue(
        &txn,
        "owner",
        "root",
        &input("b", "Request B"),
        None,
        4,
        now,
    )
    .await
    .unwrap();
    let c = queue::enqueue(
        &txn,
        "owner",
        "root",
        &input("c", "Request C"),
        None,
        4,
        now,
    )
    .await
    .unwrap();
    // Another gateway family never joins the batch; another model of the
    // family would.
    let mut other = input("d", "Request D");
    other.destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
        connection_id: "approval:1".into(),
        connection_revision: 1,
        model_id: "different-model".into(),
        profile_revision: 1,
    };
    let d = queue::enqueue(&txn, "owner", "root", &other, None, 4, now)
        .await
        .unwrap();
    let (batch, projection) =
        queue::coordination::reserve(&txn, &mut session, &b, now, &[], None, None)
            .await
            .unwrap()
            .batch()
            .unwrap();
    assert!(batch.is_current(&session, now));
    assert_eq!(session.input_revision, 4);
    assert_eq!(session.focus_epoch.input_revision, 4);
    assert_eq!(projection.messages[1].text, "Request B");
    assert_eq!(projection.messages[2].text, "Request C");
    assert_eq!(projection.messages.len(), 3);
    assert!(projection.context_conversation_id.is_none());
    assert!(projection.tools.is_empty());
    let mut rival = session.clone();
    let instant = |ms| {
        sea_orm::prelude::DateTimeUtc::from_timestamp_millis(ms)
            .unwrap()
            .to_rfc3339()
    };
    assert!(
        rival
            .begin_turn("too-soon", None, None, 1, scope.clone(), instant(now))
            .is_err()
    );
    rival
        .begin_turn("takeover", None, None, 1, scope, instant(now + 61_000))
        .unwrap();
    assert!(!batch.is_current(&rival, now + 61_000));
    assert!(
        queue::coordination::reserve(&txn, &mut session, &b, now + 1, &[], None, None)
            .await
            .unwrap()
            .batch()
            .is_none()
    );

    let turn = ModelTurn {
        text: serde_json::json!({"decisions":[
            {"request_id": b.request_id, "route": "native"},
            {"request_id": d.request_id, "route": "native"},
            {"request_id": c.request_id, "route": "invalid"},
        ]})
        .to_string(),
        tool_calls: vec![],
        stop_reason: StopReason::EndTurn,
        usage: Default::default(),
        provider_meta: Default::default(),
    };
    queue::coordination::settle(&txn, &batch, Some(&turn), now + 1)
        .await
        .unwrap();
    let b = queue::load(&txn, "owner", "root", &b.request_id)
        .await
        .unwrap()
        .unwrap();
    let c = queue::load(&txn, "owner", "root", &c.request_id)
        .await
        .unwrap()
        .unwrap();
    let d = queue::load(&txn, "owner", "root", &d.request_id)
        .await
        .unwrap()
        .unwrap();
    assert!(b.coordinated);
    assert_eq!(c.retry_at_ms, Some(now + 5_001));
    assert!(!d.coordinated);
    assert!(queue::activate(&txn, &b, 5, now + 2).await.unwrap());
    txn.commit().await.unwrap();
    assert_eq!(
        queue::recovery_heads(&db, 0, 10).await.unwrap()[0].request_id,
        b.request_id
    );
    assert_eq!(
        queue::first_pending(&db, "owner", "root")
            .await
            .unwrap()
            .unwrap()
            .request_id,
        d.request_id
    );
    let activated = queue::load(&db, "owner", "root", &b.request_id)
        .await
        .unwrap()
        .unwrap();
    let txn = db.begin().await.unwrap();
    session.main_coordination = None;
    session.input_revision = 5;
    session.latest_input_seq = 5;
    session.handled_input_seq = 4;
    session
        .conversation
        .push(desk_diagnose_core::chat::ChatMessage::text(
            "b",
            desk_diagnose_core::chat::ChatRole::User,
            "Request B",
        ));
    assert!(
        queue::fail_unclaimed(
            &txn,
            &activated,
            &mut session,
            sea_orm::prelude::DateTimeUtc::from_timestamp_millis(now + 3).unwrap(),
            MainRequestFailure::SourceUnavailable
        )
        .await
        .unwrap()
    );
    txn.commit().await.unwrap();
    assert_eq!(session.handled_input_seq, 5);
    assert!(session.terminal_error.is_some());
    assert_eq!(
        queue::recovery_heads(&db, 0, 10).await.unwrap()[0].request_id,
        d.request_id
    );
    assert!(
        queue::receipts(&db, "owner", "root", None)
            .await
            .unwrap()
            .iter()
            .any(|receipt| receipt.request_id == b.request_id
                && receipt.state == MainRequestState::Failed
                && receipt.failure == Some(MainRequestFailure::SourceUnavailable))
    );
}

#[tokio::test]
async fn coordination_protects_each_request_material_with_its_own_secrets() {
    use crate::secret_store::{self, SecretKey, SecretOrigin};
    use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};
    let TestStore { db } = setup().await;
    let key = SecretKey::new([3; 32]);
    let now = jiff::Timestamp::now().as_millisecond();
    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = PersistedAgentSession::new("root", "owner", "", 1, scope, "now");
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 4;
    session.focus_epoch.input_revision = 4;
    let txn = db.begin().await.unwrap();
    // Two queued requests each entered the same value and got their own
    // references; their stored texts still show it, as an issue body would.
    let b = queue::enqueue(
        &txn,
        "owner",
        "root",
        &input("b", "use same-long-value"),
        None,
        4,
        now,
    )
    .await
    .unwrap();
    let c = queue::enqueue(
        &txn,
        "owner",
        "root",
        &input("c", "also same-long-value"),
        None,
        4,
        now,
    )
    .await
    .unwrap();
    let mut refs = Vec::new();
    for (row, origin) in [(&b, "origin-b"), (&c, "origin-c")] {
        let entered = secret_store::prepare_owner_input(
            &txn,
            &key,
            "owner",
            &SecretOrigin::Ask {
                owner_request_id: origin,
            },
            &["<secret:in1>"],
            &["same-long-value".to_owned()],
            &desk_diagnose_core::redaction::CustomRules::none(),
            |_| true,
            now,
        )
        .await
        .unwrap()
        .entered_refs;
        secret_store::link_request(&txn, "owner", &entered, &row.request_id)
            .await
            .unwrap();
        refs.push(entered[0].clone());
    }
    assert_ne!(refs[0], refs[1]);
    let (_, projection) =
        queue::coordination::reserve(&txn, &mut session, &b, now, &[], None, Some(&key))
            .await
            .unwrap()
            .batch()
            .unwrap();
    assert_eq!(
        projection.messages[1].text,
        format!("use <secret:{}>", refs[0])
    );
    assert_eq!(
        projection.messages[2].text,
        format!("also <secret:{}>", refs[1])
    );
    assert!(projection.known_secrets.is_empty());
    let sent = desk_diagnose_core::ui_model_ids::project_request(&projection);
    assert!(
        sent.messages
            .iter()
            .all(|message| !message.text.contains("same-long-value"))
    );
}

#[tokio::test]
async fn coordination_attempts_survive_a_lost_lease() {
    use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};
    let TestStore { db } = setup().await;
    let now = jiff::Timestamp::now().as_millisecond();
    let mut session = PersistedAgentSession::new(
        "root",
        "owner",
        "",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "now",
    );
    session.surface = AgentSessionSurface::AiAgent;
    let txn = db.begin().await.unwrap();
    let mut head = queue::enqueue(
        &txn,
        "owner",
        "root",
        &input("b", "Request B"),
        None,
        2,
        now,
    )
    .await
    .unwrap();
    queue::enqueue(
        &txn,
        "owner",
        "root",
        &input("c", "Request C"),
        None,
        2,
        now,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    for attempt in 1..=3 {
        let txn = db.begin().await.unwrap();
        let time = now + i64::from(attempt) * 61_000;
        queue::coordination::reserve(&txn, &mut session, &head, time, &[], None, None)
            .await
            .unwrap()
            .batch()
            .unwrap();
        txn.commit().await.unwrap();
        head = queue::load(&db, "owner", "root", &head.request_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(head.coordination_attempts, attempt);
    }
    assert!(queue::coordination::exhausted(&head));
    let txn = db.begin().await.unwrap();
    assert!(
        queue::coordination::reserve(&txn, &mut session, &head, now + 244_000, &[], None, None)
            .await
            .unwrap()
            .batch()
            .is_none()
    );
    queue::fail_unactivated(
        &txn,
        &head,
        None,
        now + 244_000,
        MainRequestFailure::CoordinationExhausted,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let receipt = queue::receipts(&db, "owner", "root", Some(&head.request_id))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(receipt.state, MainRequestState::Failed);
    assert_eq!(
        receipt.failure,
        Some(MainRequestFailure::CoordinationExhausted)
    );
}

#[tokio::test]
async fn duplicate_intake_keeps_the_first_frozen_input_and_fifo_order() {
    let TestStore { db } = setup().await;
    let txn = db.begin().await.unwrap();
    let b = input("message-b", "Request B");
    let c = input("message-c", "Request C");
    let first = queue::enqueue(&txn, "owner", "root", &b, Some("first-connection"), 2, 100)
        .await
        .unwrap();
    assert_eq!(
        first.reply_connection_id.as_deref(),
        Some("first-connection")
    );
    let second = queue::enqueue(&txn, "owner", "root", &c, None, 2, 100)
        .await
        .unwrap();
    let retry = FrozenRequestInput {
        issue_source: None,
        destination: destination("new-default-model"),
        ..b.clone()
    };
    assert_eq!(
        queue::enqueue(
            &txn,
            "owner",
            "root",
            &retry,
            Some("retry-connection"),
            2,
            101
        )
        .await
        .unwrap(),
        first
    );
    assert!(matches!(
        queue::enqueue(
            &txn,
            "owner",
            "root",
            &input("message-b", "Changed"),
            None,
            2,
            101
        )
        .await,
        Err(AgentStoreError::Invalid(_))
    ));
    assert!(matches!(
        queue::enqueue(
            &txn,
            "owner",
            "root",
            &input("message-d", "Too many"),
            None,
            2,
            101
        )
        .await,
        Err(AgentStoreError::Capacity)
    ));
    txn.commit().await.unwrap();

    let txn = db.begin().await.unwrap();
    let claimed = queue::first_pending(&txn, "owner", "root")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed, first);
    assert_eq!(FrozenRequestInput::decode(&claimed).unwrap(), b);
    assert!(
        queue::load(&txn, "other-owner", "root", &first.request_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(queue::activate(&txn, &first, 5, 102).await.unwrap());
    txn.rollback().await.unwrap();

    let txn = db.begin().await.unwrap();
    assert!(queue::activate(&txn, &first, 5, 103).await.unwrap());
    assert!(matches!(
        queue::cancel_owner_request(&txn, "owner", "root", &first.request_id, 103).await,
        Err(AgentStoreError::Stale {
            current_revision: 5
        })
    ));
    let heads = queue::recovery_heads(&txn, 0, 10).await.unwrap();
    assert_eq!(heads.len(), 1);
    assert_eq!(heads[0].request_id, first.request_id);
    assert_eq!(FrozenRequestInput::decode(&heads[0]).unwrap(), b);
    let mut session = desk_diagnose_core::session::PersistedAgentSession::new(
        "root",
        "owner",
        "",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-08-25T00:00:00Z",
    );
    session.input_revision = 5;
    assert!(
        !queue::mark_claimed(&txn, &first.request_id, &session, "wrong-message", 104)
            .await
            .unwrap()
    );
    assert!(
        queue::mark_claimed(
            &txn,
            &first.request_id,
            &session,
            &first.client_message_id,
            104
        )
        .await
        .unwrap()
    );
    assert_eq!(
        queue::recovery_heads(&txn, 0, 10).await.unwrap(),
        vec![second.clone()]
    );
    let claimed = queue::first_pending(&txn, "owner", "root")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed, second);
    assert_eq!(FrozenRequestInput::decode(&claimed).unwrap(), c);
    let receipts = queue::receipts(&txn, "owner", "root", None).await.unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].request_id, second.request_id);
    assert_eq!(receipts[0].state, MainRequestState::Queued);
    assert!(matches!(
        queue::cancel_owner_request(&txn, "other-owner", "root", &second.request_id, 104).await,
        Err(AgentStoreError::Inaccessible)
    ));
    let cancelled = queue::cancel_owner_request(&txn, "owner", "root", &second.request_id, 104)
        .await
        .unwrap();
    assert_eq!(cancelled.state, MainRequestState::Cancelled);
    assert_eq!(
        queue::cancel_owner_request(&txn, "owner", "root", &second.request_id, 105)
            .await
            .unwrap(),
        cancelled
    );
    assert!(
        queue::receipts(&txn, "owner", "root", None)
            .await
            .unwrap()
            .is_empty()
    );
    txn.commit().await.unwrap();
    for (row, revision) in [(first, Some(5)), (second, None)] {
        let stored = queue::load(&db, "owner", "root", &row.request_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.input_revision, revision);
        assert!(stored.pending_input_json.is_none());
        assert_eq!(
            stored.reply_connection_id.as_deref(),
            revision.map(|_| "first-connection")
        );
        assert!(FrozenRequestInput::decode(&stored).is_err());
    }
    assert!(
        queue::reply_for_input(&db, "owner", "root", 5)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        queue::reply_for_input(&db, "other-owner", "root", 5)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        queue::reply_for_input(&db, "owner", "root", 4)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        queue::first_pending(&db, "owner", "root")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn workbench_dispatch_proposals_are_scoped_and_activation_is_atomic() {
    use desk_diagnose_core::{
        chat::{ModelTurn, StopReason},
        model_egress::ModelEgressPolicy,
        native_ids::{self, Kind},
        session::{AgentSessionSurface, PersistedAgentSession},
    };
    let TestStore { db } = setup().await;
    let now = crate::datetime::utc_now();
    let ms = now.timestamp_millis();
    let mut root = PersistedAgentSession::new_workbench_coordinator(
        "owner",
        "root",
        None,
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        &now.to_rfc3339(),
    )
    .unwrap();
    root.surface = AgentSessionSurface::AiAgent;
    let txn = db.begin().await.unwrap();
    let mut original = input("b", "Work B");
    original.ask.target_refs.push("selected-device".into());
    original
        .targets
        .push(desk_diagnose_core::dynamic_run::AgentInputTarget {
            reference: "selected-device".into(),
            device_id: "9".into(),
            member_generation: Some(1),
        });
    let b = queue::enqueue(&txn, "owner", "root", &original, None, 4, ms)
        .await
        .unwrap();
    let c = queue::enqueue(&txn, "owner", "root", &input("c", "Work C"), None, 4, ms)
        .await
        .unwrap();
    let (batch, request) = queue::coordination::reserve(&txn, &mut root, &b, ms, &[], None, None)
        .await
        .unwrap()
        .batch()
        .unwrap();
    assert!(!request.messages[0].text.contains("selected-device"));
    let scope = request
        .messages
        .iter()
        .find(|message| message.text.contains("selected-device"))
        .unwrap();
    assert_eq!(
        scope
            .data_envelope
            .as_ref()
            .unwrap()
            .provenance
            .source_envelope_ids,
        ["user-message-b"]
    );
    let policy = ModelEgressPolicy {
        destination: batch.destination.clone(),
        selected_source_tools: Default::default(),
        export_authorization_id: "test-dispatch-output".into(),
        now_unix_ms: ms as u64,
        byte_cap: desk_diagnose_core::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: false,
    };
    let accepted = policy.authorize_request(request).unwrap();
    let mut turn = ModelTurn {
        text: serde_json::json!({"decisions":[
            {"request_id":b.request_id,"route":"worker","dispatch":{}},
            {"request_id":c.request_id,"route":"worker","dispatch":{"target_refs":["other-device"]}},
        ]}).to_string(),
        stop_reason: StopReason::EndTurn,
        ..Default::default()
    };
    turn.provider_meta.data_envelope = Some(
        policy
            .derive_model_output_envelope(&turn, &accepted.input_envelopes)
            .unwrap(),
    );
    queue::coordination::settle(&txn, &batch, Some(&turn), ms + 1)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let b = queue::load(&db, "owner", "root", &b.request_id)
        .await
        .unwrap()
        .unwrap();
    let c = queue::load(&db, "owner", "root", &c.request_id)
        .await
        .unwrap()
        .unwrap();
    assert!(queue::coordination::has_route(&b));
    assert!(!b.coordinated && b.first_worker_request_id.is_none());
    assert!(!queue::coordination::has_route(&c));
    assert!(c.retry_at_ms.is_some());

    let worker = native_ids::stable(Kind::Task, &b.request_id);
    let txn = db.begin().await.unwrap();
    assert!(
        queue::activate_with_dispatch(&txn, &b, None, 1, ms + 2, Some(&worker))
            .await
            .unwrap()
    );
    txn.rollback().await.unwrap();
    assert_eq!(
        queue::load(&db, "owner", "root", &b.request_id)
            .await
            .unwrap(),
        Some(b.clone())
    );

    let txn = db.begin().await.unwrap();
    assert!(
        queue::activate_with_dispatch(&txn, &b, None, 1, ms + 3, Some(&worker))
            .await
            .unwrap()
    );
    assert!(
        !queue::activate_with_dispatch(&txn, &b, None, 1, ms + 4, Some(&worker))
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();
    let saved = queue::load(&db, "owner", "root", &b.request_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.first_worker_request_id.as_deref(),
        Some(worker.as_str())
    );
    assert!(
        saved.coordinated
            && saved.pending_input_json.is_none()
            && saved.first_dispatch_json.is_none()
    );
}

#[tokio::test]
async fn enqueue_tracked_distinguishes_replay_and_cancel_cleans_linked_uploads() {
    let TestStore { db } = setup().await;
    let prepared =
        desk_diagnose_core::conversation_attachment::upload::prepare_upload("q.txt", b"hello")
            .unwrap();
    let staged = crate::upload_store::stage(&db, "owner", &prepared, 10)
        .await
        .unwrap();

    let mut req_input = input("m-up", "See uploaded file");
    req_input.ask.upload_ids = vec![staged.id.clone()];

    let txn = db.begin().await.unwrap();
    let (row, created) = queue::enqueue_tracked(&txn, "owner", "root", &req_input, None, 4, 100)
        .await
        .unwrap();
    assert!(created);
    crate::upload_store::link_request(
        &txn,
        "owner",
        std::slice::from_ref(&staged.id),
        &row.request_id,
    )
    .await
    .unwrap();
    let (replayed, replay_created) =
        queue::enqueue_tracked(&txn, "owner", "root", &req_input, None, 4, 101)
            .await
            .unwrap();
    assert!(!replay_created);
    assert_eq!(replayed.request_id, row.request_id);
    txn.commit().await.unwrap();

    let txn = db.begin().await.unwrap();
    queue::cancel_owner_request(&txn, "owner", "root", &row.request_id, 200)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    assert!(
        crate::entity::agent_upload::Entity::find_by_id(&staged.id)
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );
}

fn steering_message(id: &str) -> desk_diagnose_core::chat::ChatMessage {
    desk_diagnose_core::model_message_labels::model_bound_user_message(
        id.into(),
        id.into(),
        destination("model"),
    )
    .unwrap()
}

fn steering_session() -> desk_diagnose_core::session::PersistedAgentSession {
    use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession, TurnState};
    let mut session = PersistedAgentSession::new(
        "root",
        "owner",
        "",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "now",
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.turn_state = TurnState::Running;
    session.current_turn_id = Some("turn-1".into());
    session.bind_agent_input_targets(&[]).unwrap();
    session.conversation.push(steering_message("original"));
    session
}

#[tokio::test]
async fn steering_queued_during_approval_follows_its_release_but_not_a_new_wait() {
    use desk_diagnose_core::{
        chat::{ChatMessage, ToolCallRef},
        session::{AwaitingPermission, TriggerOrigin, TurnState},
    };
    let TestStore { db } = setup().await;
    let mut session = steering_session();
    session.adopt_trigger(TriggerOrigin::User, "turn-1");
    session.conversation.push(ChatMessage::agent_tool_calls(
        "assistant",
        String::new(),
        vec![ToolCallRef {
            id: "paused".into(),
            name: "app_list".into(),
            arguments_json: "{}".into(),
        }],
    ));
    let pause = |id: &str| AwaitingPermission {
        tool_call_id: "paused".into(),
        request_id: id.into(),
        ..Default::default()
    };
    session.pause_for_permission(pause("approval"));
    session.finish_turn(TurnState::Idle, "paused");
    session.steering_phase = 196;
    let expected = session.steer_target().unwrap();
    let now = jiff::Timestamp::now().as_millisecond();
    let txn = db.begin().await.unwrap();
    let row = queue::enqueue(&txn, "owner", "root", &input("b", "b"), None, 1, now)
        .await
        .unwrap();
    session.version = 200;
    session
        .claim_permission_resume(
            "approval",
            "resume",
            None,
            None,
            session.policy_revision,
            session.scope_snapshot.clone(),
            "now",
        )
        .unwrap();
    let message = steering_message("b");
    let mut next = session.clone();
    next.pause_for_permission(pause("new-approval"));
    assert!(
        queue::steering::check_target(&txn, &mut next, &expected, &row, &[], &message, now)
            .await
            .is_err()
    );
    queue::steering::check_target(&txn, &mut session, &expected, &row, &[], &message, now)
        .await
        .unwrap();
    assert_eq!(session.steering.unwrap().members.len(), 1);
}

#[tokio::test]
async fn steering_only_follows_frozen_inputs_through_phases_of_the_same_turn() {
    let TestStore { db } = setup().await;
    let now = jiff::Timestamp::now().as_millisecond();
    let mut session = steering_session();
    let expected = session.steer_target().unwrap();
    use desk_agent_protocol::ai_agent::AgentInputIntent;
    use desk_diagnose_core::proposal_review::{DecisionKind, DecisionPause};
    let txn = db.begin().await.unwrap();
    let row = queue::enqueue(&txn, "owner", "root", &input("b", "b"), None, 1, now)
        .await
        .unwrap();
    session.steering_phase = 64;
    let live = session.steer_target().unwrap();
    let mut direct = input("c", "c");
    direct.ask.intent = AgentInputIntent::Steer {
        expected: expected.clone(),
    };
    let direct = queue::enqueue(&txn, "owner", "root", &direct, None, 1, now)
        .await
        .unwrap();
    assert!(
        queue::steering::check_target(
            &txn,
            &mut session,
            &expected,
            &direct,
            &[],
            &steering_message("c"),
            now
        )
        .await
        .is_err()
    );
    let mut invalid = std::array::from_fn::<_, 5, _>(|_| expected.clone());
    invalid[0].anchor = "turn-2".into();
    invalid[1].control_revision += 1;
    invalid[2].input_revision += 1;
    invalid[3].phase_version = 65;
    invalid[4].phase_version = -1;
    let b = steering_message("b");
    for stale in invalid {
        assert!(
            queue::steering::check_target(&txn, &mut session, &stale, &row, &[], &b, now)
                .await
                .is_err()
        );
    }
    let mut paused = session.clone();
    paused.decision_pause = Some(DecisionPause {
        kind: DecisionKind::OwnerQuestion,
        id: "question".into(),
        turn_id: "turn-1".into(),
        call_id: "ask".into(),
        input_revision: 1,
        requested_at_unix_ms: 1,
    });
    let wait = paused.steer_target().unwrap();
    let mut stale_wait = wait.clone();
    stale_wait.phase_version -= 1;
    for stale in [&expected, &stale_wait] {
        assert!(
            queue::steering::check_target(&txn, &mut paused, stale, &row, &[], &b, now)
                .await
                .is_err()
        );
    }
    queue::steering::check_target(&txn, &mut paused, &wait, &row, &[], &b, now)
        .await
        .unwrap();
    assert!(
        queue::steering::check_target(&txn, &mut paused, &stale_wait, &row, &[], &b, now)
            .await
            .is_err()
    );
    assert!(session.steering.is_none());
    queue::steering::check_target(&txn, &mut session, &expected, &row, &[], &b, now)
        .await
        .unwrap();
    assert_eq!(session.steering.as_ref().unwrap().target, live);
    session.input_revision += 1;
    assert!(
        queue::steering::activate(&txn, &row, &session, &expected, now)
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();
    let receipt = queue::receipts(&db, "owner", "root", Some(&row.request_id))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(receipt.steer_target, Some(expected));
}

#[tokio::test]
async fn steering_head_serializes_release_and_invalidates_inflight_activation() {
    let TestStore { db } = setup().await;
    let now = jiff::Timestamp::now().as_millisecond();
    let mut session = steering_session();
    session.steering_phase = 64;
    let expected = session.steer_target().unwrap();
    let mut ids = Vec::new();
    for (index, id) in ["b", "c", "d"].into_iter().enumerate() {
        let txn = db.begin().await.unwrap();
        let row = queue::enqueue(
            &txn,
            "owner",
            "root",
            &input(id, id),
            Some(if index == 0 {
                "browser"
            } else {
                "other-browser"
            }),
            1,
            now,
        )
        .await
        .unwrap();
        let old_claim = queue::claim_activation(&txn, &row).await.unwrap().unwrap();
        let row = queue::load(&txn, "owner", "root", &row.request_id)
            .await
            .unwrap()
            .unwrap();
        if index == 1 {
            // A stop and explicit queue resume rotate control before the
            // pending head is claimed. Only the fresh target can join it.
            let mut resumed = session.clone();
            resumed.control_revision += 2;
            let fresh = resumed.steer_target().unwrap();
            assert_ne!(fresh, expected);
            assert!(
                queue::steering::check_target(
                    &txn,
                    &mut resumed,
                    &expected,
                    &row,
                    &[],
                    &steering_message(id),
                    now
                )
                .await
                .is_err()
            );
            queue::steering::check_target(
                &txn,
                &mut resumed,
                &fresh,
                &row,
                &[],
                &steering_message(id),
                now,
            )
            .await
            .unwrap();
            let round = resumed.steering.unwrap();
            assert_eq!(round.members.len(), 2);
            assert_eq!(round.target, fresh);
        }
        // The second click can arrive after the new turn has already claimed the head.
        let mut submitted = expected.clone();
        if index == 1 {
            submitted.phase_version -= 1;
        }
        queue::steering::check_target(
            &txn,
            &mut session,
            &submitted,
            &row,
            &[],
            &steering_message(id),
            now,
        )
        .await
        .unwrap();
        session.input_revision += 1;
        session.bind_agent_input_targets(&[]).unwrap();
        session.conversation.push(steering_message(id));
        assert!(
            queue::steering::activate(&txn, &row, &session, &submitted, now)
                .await
                .unwrap()
        );
        assert_eq!(
            queue::record_activation_failure(&txn, &row, old_claim, now, None)
                .await
                .unwrap(),
            queue::ActivationFailureOutcome::Stale
        );
        ids.push(row.request_id.clone());
        let head = &ids[if index == 2 { 2 } else { 0 }];
        let turn = format!("steer-{head}");
        session.current_turn_id = Some(turn.clone());
        session.bind_adjustments(&turn).unwrap();
        let pending = queue::steering::next_page(&txn, 0, 8)
            .await
            .unwrap()
            .remove(0);
        let driver = queue::steering::driver(&txn, pending)
            .await
            .unwrap()
            .unwrap();
        assert!(
            queue::steering::stream::attempt(
                &driver,
                queue::mark_claimed(&txn, &row.request_id, &session, id, now)
            )
            .await
            .0
            .unwrap()
        );
        txn.commit().await.unwrap();
        let heads = queue::steering::next_page(&db, 0, 8).await.unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].request_id, ids[if index == 2 { 2 } else { 0 }]);
        if index == 1 {
            queue::steering::run(&db, "root", Some(2), async {
                assert!(queue::steering::release_on(&db, None).await.is_err());
                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    queue::steering::wait_for_adjustment(),
                )
                .await
                .unwrap();
            })
            .await;
            queue::steering::run(&db, "root", Some(3), async {
                let txn = db.begin().await.unwrap();
                queue::steering::release_on(&txn, Some(session.lease_token))
                    .await
                    .unwrap();
                txn.rollback().await.unwrap();
                assert_eq!(
                    queue::steering::next_page(&db, 0, 8).await.unwrap().len(),
                    1
                );
                // A lost preparer has no right to release the next attempt,
                // even though all members and input revisions are unchanged.
                let previous_lease = session.lease_token;
                let txn = db.begin().await.unwrap();
                queue::steering::reopen_preparing(&txn, &mut session)
                    .await
                    .unwrap();
                txn.commit().await.unwrap();
                assert!(session.steering.as_ref().unwrap().turn_id.is_none());
                assert!(
                    session
                        .conversation
                        .iter()
                        .skip(1)
                        .all(|m| m.turn_id.is_none())
                );
                assert!(
                    queue::steering::release_on(&db, Some(previous_lease))
                        .await
                        .is_err()
                );
                session.lease_token += 1;
                session.current_turn_id = Some(turn.clone());
                session.bind_adjustments(&turn).unwrap();
                let txn = db.begin().await.unwrap();
                let pending = queue::steering::next_page(&txn, 0, 8)
                    .await
                    .unwrap()
                    .remove(0);
                let driver = queue::steering::driver(&txn, pending)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    queue::steering::stream::attempt(
                        &driver,
                        queue::mark_claimed(&txn, &row.request_id, &session, id, now)
                    )
                    .await
                    .0
                    .unwrap()
                );
                txn.commit().await.unwrap();
                assert!(
                    queue::steering::release_on(&db, Some(previous_lease))
                        .await
                        .is_err()
                );
                let txn = db.begin().await.unwrap();
                queue::steering::release_on(&txn, Some(session.lease_token))
                    .await
                    .unwrap();
                txn.commit().await.unwrap();
            })
            .await;
            assert!(
                queue::steering::next_page(&db, 0, 8)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(session.steering.as_ref().unwrap().members.len(), 2);
            assert_eq!(
                queue::reply_for_input(&db, "owner", "root", 3)
                    .await
                    .unwrap(),
                Some((ids[0].clone(), "browser".into()))
            );
        }
    }
    assert!(session.is_turn_target(&expected));
    assert_eq!(session.steering.unwrap().members.len(), 1);
}

#[tokio::test]
async fn steering_preparation_has_one_stream_across_retries_and_append() {
    use desk_agent_protocol::agent_event::{AgentEvent, AgentEventKind};
    use desk_diagnose_core::model_profile::ModelUseCase;
    use queue::steering::stream;
    let TestStore { db } = setup().await;
    let mut row = queue::enqueue(&db, "owner", "root", &input("b", "b"), None, 1, 1)
        .await
        .unwrap();
    let head = row.request_id.clone();
    row.steering_head_id = Some(head.clone());
    for revision in [2, 3, 3] {
        let winning = row.input_revision == Some(revision);
        row.input_revision = Some(revision);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        stream::attempt(&row, async {
            let turn_id = stream::turn_id().unwrap();
            assert_eq!(turn_id, format!("steer-{head}"));
            stream::forward(&tx, AgentEvent::turn_started(&head, 2, &turn_id));
            stream::dispatched(ModelUseCase::ContextCompression);
            stream::forward(&tx, AgentEvent::status(&head, 3, "preparing"));
            assert!(rx.try_recv().is_err());
            if winning {
                stream::dispatched(ModelUseCase::Agent);
                stream::dispatched(ModelUseCase::Agent);
                stream::forward(&tx, AgentEvent::partial(&head, 4, "fresh"));
                let start = rx.recv().await.unwrap();
                assert_eq!((start.kind, start.seq), (AgentEventKind::TurnStarted, 0));
                let delta = rx.recv().await.unwrap();
                assert_eq!((delta.kind, delta.seq), (AgentEventKind::Partial, 1));
                for event in [start, delta] {
                    assert_eq!(event.turn_id.as_ref(), Some(&turn_id));
                    assert_eq!(event.input_revision, Some(3));
                    assert_eq!(event.main_request_session_id.as_deref(), Some("root"));
                    assert_eq!(event.main_request_id.as_ref(), Some(&head));
                }
            } else {
                stream::forward(
                    &tx,
                    AgentEvent::error(&head, 4, queue::steering::interrupted()),
                );
            }
            drop(tx);
            assert!(matches!(
                rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            ));
        })
        .await;
    }
}

#[tokio::test]
async fn deferred_input_review_prevents_batching_in_coordination_reserve() {
    use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};

    let TestStore { db } = setup().await;
    let now = 1_000_000i64;
    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };

    // Baseline: two normal requests (deferred_input_review = false) batch together.
    let txn = db.begin().await.unwrap();
    let mut session =
        PersistedAgentSession::new("root-normal", "owner", "", 1, scope.clone(), "now");
    session.surface = AgentSessionSurface::AiAgent;
    let first = queue::enqueue(
        &txn,
        "owner",
        "root-normal",
        &input("n1", "One"),
        None,
        8,
        now,
    )
    .await
    .unwrap();
    queue::enqueue(
        &txn,
        "owner",
        "root-normal",
        &input("n2", "Two"),
        None,
        8,
        now,
    )
    .await
    .unwrap();
    assert!(matches!(
        queue::coordination::reserve(&txn, &mut session, &first, now, &[], None, None)
            .await
            .unwrap(),
        queue::coordination::Reservation::Reserved(_)
    ));
    txn.rollback().await.unwrap();

    // Second row deferred -> only head eligible -> Unbatched.
    let txn = db.begin().await.unwrap();
    let mut session = PersistedAgentSession::new("root-def2", "owner", "", 1, scope.clone(), "now");
    session.surface = AgentSessionSurface::AiAgent;
    let head = queue::enqueue(
        &txn,
        "owner",
        "root-def2",
        &input("d1", "One"),
        None,
        8,
        now,
    )
    .await
    .unwrap();
    queue::enqueue_with_deferred_review(
        &txn,
        "owner",
        "root-def2",
        &input("d2", "Two"),
        None,
        8,
        true,
        now,
    )
    .await
    .unwrap();
    assert!(matches!(
        queue::coordination::reserve(&txn, &mut session, &head, now, &[], None, None)
            .await
            .unwrap(),
        queue::coordination::Reservation::Unbatched
    ));
    txn.rollback().await.unwrap();

    // Head row deferred -> Unbatched.
    let txn = db.begin().await.unwrap();
    let mut session = PersistedAgentSession::new("root-def1", "owner", "", 1, scope, "now");
    session.surface = AgentSessionSurface::AiAgent;
    let head = queue::enqueue_with_deferred_review(
        &txn,
        "owner",
        "root-def1",
        &input("h1", "One"),
        None,
        8,
        true,
        now,
    )
    .await
    .unwrap()
    .0;
    queue::enqueue(
        &txn,
        "owner",
        "root-def1",
        &input("h2", "Two"),
        None,
        8,
        now,
    )
    .await
    .unwrap();
    assert!(matches!(
        queue::coordination::reserve(&txn, &mut session, &head, now, &[], None, None)
            .await
            .unwrap(),
        queue::coordination::Reservation::Unbatched
    ));
    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn fail_content_blocked_on_enforces_claim_and_clears_payload() {
    use crate::entity::agent_main_request as request;
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};

    let TestStore { db } = setup().await;
    let now = 2_000_000i64;
    let txn = db.begin().await.unwrap();
    let (row, created) = queue::enqueue_with_deferred_review(
        &txn,
        "owner",
        "root-blocked",
        &input("b1", "blocked input"),
        Some("conn-1"),
        8,
        true,
        now,
    )
    .await
    .unwrap();
    assert!(created);
    let mut active: request::ActiveModel = row.clone().into();
    active.activation_claim = Set(7);
    active.first_dispatch_json = Set(Some("{}".into()));
    active.activation_retry_at_ms = Set(Some(now + 5_000));
    active.update(&txn).await.unwrap();

    // Stale claim is rejected without modifying the row.
    assert!(
        !queue::fail_content_blocked_on(&txn, &row.request_id, 6, now + 10)
            .await
            .unwrap()
    );
    let unchanged = request::Entity::find_by_id(row.id)
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.state, queue::QUEUED);
    assert!(unchanged.deferred_input_review);
    assert!(unchanged.pending_input_json.is_some());

    // Matching claim closes the row atomically.
    assert!(
        queue::fail_content_blocked_on(&txn, &row.request_id, 7, now + 20)
            .await
            .unwrap()
    );
    let failed = request::Entity::find_by_id(row.id)
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.state, "failed");
    assert!(failed.failure.is_none());
    assert_eq!(
        failed.failure_error_code,
        Some(desk_utils::error::DeskErrorCode::AI_CONTENT_BLOCKED.code())
    );
    let receipts = queue::receipts(&txn, "owner", "root-blocked", Some(&row.request_id))
        .await
        .unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].state, MainRequestState::Failed);
    assert!(receipts[0].failure.is_none());
    assert_eq!(
        receipts[0].error_code,
        Some(desk_utils::error::DeskErrorCode::AI_CONTENT_BLOCKED.code())
    );
    assert!(!failed.deferred_input_review);
    assert!(failed.pending_input_json.is_none());
    assert!(failed.first_dispatch_json.is_none());
    assert!(failed.reply_connection_id.is_none());
    assert!(failed.activation_retry_at_ms.is_none());
    assert_eq!(failed.updated_at_ms, now + 20);

    // Repeating on a failed row is a no-op returning false.
    assert!(
        !queue::fail_content_blocked_on(&txn, &row.request_id, 7, now + 30)
            .await
            .unwrap()
    );
    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn clear_deferred_input_review_on_updates_only_when_true() {
    use crate::entity::agent_main_request as request;
    use sea_orm::EntityTrait;

    let TestStore { db } = setup().await;
    let now = 3_000_000i64;
    let txn = db.begin().await.unwrap();
    let (row, _) = queue::enqueue_with_deferred_review(
        &txn,
        "owner",
        "root-clear",
        &input("c1", "deferred"),
        None,
        8,
        true,
        now,
    )
    .await
    .unwrap();
    assert!(row.deferred_input_review);

    queue::clear_deferred_input_review_on(&txn, &row.request_id, now + 100)
        .await
        .unwrap();
    let cleared = request::Entity::find_by_id(row.id)
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    assert!(!cleared.deferred_input_review);
    assert_eq!(cleared.updated_at_ms, now + 100);

    // Calling again when already false does not bump updated_at_ms.
    queue::clear_deferred_input_review_on(&txn, &row.request_id, now + 200)
        .await
        .unwrap();
    let untouched = request::Entity::find_by_id(row.id)
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    assert!(!untouched.deferred_input_review);
    assert_eq!(untouched.updated_at_ms, now + 100);
    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn resumed_source_on_preserves_pending_safety_review_placeholder() {
    use crate::entity::agent_delegation_group as group_row;
    use desk_diagnose_core::{
        model_message_labels::model_bound_user_message,
        session::{AgentSessionSurface, PersistedAgentSession},
        subagent::{
            DelegationSource,
            creation::{
                AcceptedOwnerSource, CreationEnvelope, PENDING_SAFETY_REVIEW_OWNER_PLACEHOLDER,
            },
        },
    };
    use sea_orm::{ActiveModelTrait, Set};

    let TestStore { db } = setup().await;
    let now = 4_000_000i64;
    let txn = db.begin().await.unwrap();
    let mut frozen = input("p1", "secret unreviewed text");
    frozen.device_id = "dev-1".into();
    let row = queue::enqueue(&txn, "owner", "root-pending", &frozen, None, 8, now)
        .await
        .unwrap();
    assert!(queue::activate(&txn, &row, 1, now + 1).await.unwrap());

    let mut session = PersistedAgentSession::new(
        "root-pending",
        "owner",
        "dev-1",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-12-28T00:00:00Z",
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.control_revision = 1;
    session.latest_input_seq = 1;
    session.handled_input_seq = 0;
    let mut original = model_bound_user_message(
        "p1".into(),
        "secret unreviewed text".into(),
        frozen.destination,
    )
    .unwrap();
    original.turn_id = None;
    session.conversation.push(original.clone());

    let creation = CreationEnvelope::capture_pending_safety_review(
        &session,
        DelegationSource::UserInput { input_revision: 1 },
        &original,
        None,
        AcceptedOwnerSource {
            targets: &[],
            main_request_id: Some(&row.request_id),
        },
    )
    .unwrap();
    let mut group = creation.new_group(None).unwrap();
    group.parent_active = false;
    session.delegation_group_id = Some(group.group_id.clone());
    session.control_revision = 2;

    group_row::ActiveModel {
        group_id: Set(group.group_id.clone()),
        root_conversation_id: Set(group.root_conversation_id.clone()),
        actor_id: Set(group.actor_id.clone()),
        device_id: Set(group.device_id.clone()),
        source_workbench_id: Set(None),
        source_goal_id: Set(None),
        source_schedule_id: Set(None),
        source_occurrence_id: Set(None),
        source_admission: Set("open".into()),
        source_epoch: Set(1),
        parent_input_revision: Set(1),
        parent_control_revision: Set(1),
        parent_active: Set(false),
        state_json: Set(serde_json::to_string(&group).unwrap()),
        creation_envelope_json: Set(serde_json::to_string(&creation).unwrap()),
        model_binding_json: Set(serde_json::to_string(&creation.model_destination).unwrap()),
        version: Set(1),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&txn)
    .await
    .unwrap();

    let resumed = queue::steering::resumed_source_on(&txn, &session)
        .await
        .unwrap()
        .expect("resumed source");
    assert!(resumed.is_pending_safety_review());
    assert_eq!(resumed.parent_control_revision, 2);
    assert_eq!(
        resumed.owner_requirement.text,
        PENDING_SAFETY_REVIEW_OWNER_PLACEHOLDER
    );
    assert!(
        !resumed
            .owner_requirement
            .text
            .contains("secret unreviewed text")
    );
    txn.rollback().await.unwrap();
}
