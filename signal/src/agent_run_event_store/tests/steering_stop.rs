use super::*;
use crate::{agent_subagent_store::SubAgentStore, entity::agent_delegation_group as groups};
use desk_agent_protocol::ai_agent::subagent::AiAgentStopControl;
use desk_diagnose_core::seam::{ClaimTurnParams, SessionSeam};
use desk_diagnose_core::subagent::group::DelegationGroup;

async fn group(db: &DatabaseConnection, id: &str) -> DelegationGroup {
    let row = groups::Entity::find()
        .filter(groups::Column::GroupId.eq(id))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    desk_agent_data_store::delegation_group::decode_group(&row).unwrap()
}

async fn session(db: &DatabaseConnection, root: &str) -> Box<PersistedAgentSession> {
    let row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(root))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    PersistedAgentSession::decode_boxed_json(&row.state_json).unwrap()
}

pub(super) async fn verify(
    db: &DatabaseConnection,
    queued: &[(AppendUserFollowupParams, String)],
    revoked: bool,
) {
    let (input, id) = &queued[0];
    let (root, actor, device) = (&input.run_id, &input.actor_id, &input.device_id);
    let controls = SubAgentStore::new(db.clone());
    let original = session(db, root).await;
    let revision = original.input_revision;
    let control = original.control_revision;
    let old_group = original.delegation_group_id.as_deref().unwrap();
    let budget = original.adjustment_budget_group_id.as_deref().unwrap();
    let ledger = group(db, budget).await;
    let stop = |key: &str, version| AiAgentStopControl {
        client_request_id: key.into(),
        expected_input_revision: revision,
        expected_control_revision: version,
        subagent_choice: None,
    };
    let before = main_request::steering::next_page(db, 0, 10)
        .await
        .unwrap()
        .remove(0);
    let mut obsolete = main_request::steering::driver(db, before)
        .await
        .unwrap()
        .unwrap();
    let stopped = controls
        .stop_for_owner(root, actor, device, &stop("stop-pending", control))
        .await
        .unwrap()
        .result
        .control_revision;
    assert!(!group(db, old_group).await.parent_active);
    assert!(
        main_request::recovery_heads(db, 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        main_request::steering::next_page(db, 0, 10).await.unwrap()[0].request_id,
        queued[3].1
    );
    let resumed = controls
        .resume_main_queue_for_owner(root, actor, device, stopped)
        .await
        .unwrap();
    assert_eq!(
        controls
            .resume_main_queue_for_owner(root, actor, device, stopped)
            .await
            .unwrap(),
        resumed
    );
    let current = session(db, root).await;
    let now = jiff::Timestamp::now().as_millisecond();
    use desk_agent_protocol::ai_agent::MainRequestFailure;
    assert!(
        !main_request::steering::exhausted_on(
            db,
            &obsolete,
            &current,
            MainRequestFailure::DestinationChanged,
            now
        )
        .await
        .unwrap()
    );
    assert!(
        !main_request::steering::claim_preparation_on(db, &mut obsolete, &current, now)
            .await
            .unwrap()
    );
    let active = current.delegation_group_id.as_deref().unwrap();
    assert_ne!(active, old_group);
    assert!(!group(db, old_group).await.parent_active);
    assert_eq!(current.adjustment_budget_group_id.as_deref(), Some(budget));
    assert_eq!(group(db, budget).await, ledger);
    let planning = group(db, active).await;
    assert!(planning.can_interpret(revision, resumed));
    assert!(!planning.can_interpret(revision, control));
    assert!(current.steer_target().is_none());
    assert_eq!(current.steering.as_ref().unwrap().members.len(), 3);

    if revoked {
        // Only the first member reads the issue. Revocation must fail all
        // members, even though the newest input alone would still be allowed.
        let executor = crate::ai_agent_orchestrator::main_requests::SignalMainRequestExecutor::new(
            db.clone(),
            actix_web::web::Data::new(
                desk_signal_facade::model::connection::SharedConnectionMap::new_oss(),
            ),
            std::sync::Arc::new(crate::ai_agent_gate::AiAgentGate::new(
                desk_agent_protocol::ai_agent::AiAgentSettings {
                    revision: 1,
                    enabled: true,
                },
            )),
        );
        let closed = async {
            while !main_request::steering::next_page(db, 0, 10)
                .await
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                () = executor.run_adjustments() => panic!("adjustment executor exited"),
                () = closed => {}
            }
        })
        .await
        .expect("revoked steering group did not close");
        for index in [0, 2, 3] {
            let row = main_request::load(db, actor, root, &queued[index].1)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.failure.as_deref(), Some("source_unavailable"));
            assert!(row.pending_input_json.is_none());
        }
        assert_eq!(
            main_request::recovery_heads(db, 0, 10).await.unwrap()[0].request_id,
            queued[1].1
        );
        return;
    }
    let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .with_client_metadata(input.client_conversation_id.clone(), input.surface)
        .with_expected_input_revision(revision)
        .with_queued_input(id.clone(), input.message.message_id.clone());
    let params = ClaimTurnParams {
        conversation_id: root.clone(),
        actor_id: actor.clone(),
        device_id: device.clone(),
        policy_revision: input.policy_revision,
        current_pdp_scope: input.current_scope.clone(),
        turn_id: "resumed-steering".into(),
        request_id: None,
        connection_id: None,
        trigger_origin: desk_diagnose_core::session::TriggerOrigin::User,
        now: input.created_at.clone(),
    };
    let (stale, _) =
        main_request::steering::stream::attempt(&obsolete, sessions.claim_turn(params.clone()))
            .await;
    assert!(stale.is_err());
    let head = main_request::steering::next_page(db, 0, 10)
        .await
        .unwrap()
        .remove(0);
    let mut driver = main_request::steering::driver(db, head)
        .await
        .unwrap()
        .unwrap();
    assert!(
        main_request::steering::claim_preparation_on(db, &mut driver, &current, now)
            .await
            .unwrap()
    );
    let (claimed, _) =
        main_request::steering::stream::attempt(&driver, sessions.claim_turn(params.clone())).await;
    let claimed = claimed.unwrap();
    assert_eq!(claimed.control_revision, resumed);
    assert_eq!(
        claimed.steering.as_ref().unwrap().turn_id.as_deref(),
        Some("resumed-steering")
    );
    let stopped = controls
        .stop_for_owner(root, actor, device, &stop("stop-claimed", resumed))
        .await
        .unwrap()
        .result
        .control_revision;
    controls
        .resume_main_queue_for_owner(root, actor, device, stopped)
        .await
        .unwrap();
    assert!(!group(db, active).await.parent_active);
    let ended = session(db, root).await;
    assert!(ended.steering.is_none());
    for index in [0, 2, 3] {
        let row = main_request::load(db, actor, root, &queued[index].1)
            .await
            .unwrap()
            .unwrap();
        assert!(row.pending_input_json.is_none());
        assert_eq!(row.state, "activated");
    }
    assert_eq!(
        main_request::recovery_heads(db, 0, 10).await.unwrap()[0].request_id,
        queued[1].1
    );
    assert!(sessions.claim_turn(params).await.is_err());
}
