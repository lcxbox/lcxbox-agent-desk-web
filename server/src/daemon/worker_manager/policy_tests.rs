//! What the daemon does with a worker's answer to a published policy.
//!
//! Kept out of `tests.rs`, which is Windows-only because it covers the launch
//! path's token selection: policy distribution runs on every platform and the
//! host forms that exercise it most (portable, desk-server) are not Windows
//! services at all.

use super::*;

#[tokio::test]
async fn application_policy_timeout_or_inexact_ack_retires_the_worker() {
    for mismatch in [
        "timeout",
        "revision",
        "application_scope",
        "communication_send",
        "generic_semantic_ui",
    ] {
        let (manager, _worker_rx) = test_manager();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        manager.install_active_for_test(tx).await;
        let policy = desk_ipc_protocol::message::ComputerUseLocalPolicyPayload {
            allow_screen: false,
            allow_logs: true,
            enabled: false,
            browser_semantic: false,
            communication_handoff: false,
            communication_send: false,
            observe: false,
            office_semantic: false,
            iwork_semantic: false,
            generic_semantic_ui: false,
            raw_input_fallback: false,
            operation_id: String::new(),
            revision: 1,
            allowed_application_paths: vec![],
        };
        let publish = manager.publish_local_policy(policy, Duration::from_millis(20));
        let worker = async {
            if let Some(ServiceToWorker::UpdateComputerUseLocalPolicy(mut payload)) =
                rx.recv().await
            {
                if mismatch != "timeout" {
                    if mismatch == "revision" {
                        payload.revision = 0;
                    } else if mismatch == "communication_send" {
                        payload.communication_send = !payload.communication_send;
                    } else if mismatch == "generic_semantic_ui" {
                        payload.generic_semantic_ui = !payload.generic_semantic_ui;
                    } else {
                        payload
                            .allowed_application_paths
                            .push("/mismatched-application".into());
                    }
                    manager.note_local_policy_applied(payload);
                }
            } else {
                panic!("expected application policy");
            }
        };
        let (result, ()) = tokio::join!(publish, worker);
        assert!(result.is_err());
        assert!(manager.local_policy_acks.lock().unwrap().is_empty());
        assert!(
            manager
                .send_to_worker(ServiceToWorker::Shutdown)
                .await
                .is_err()
        );
    }
}

/// Policy failure retires the workers removed by shutdown, answering their
/// pending requests and reporting their identities for command settlement.
#[tokio::test]
async fn retiring_workers_on_an_unacknowledged_policy_ends_their_central_requests() {
    let (manager, _worker_rx) = test_manager();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut retired = manager.take_retired_worker_receiver().unwrap();
    let incarnation = manager.install_active_for_test(tx).await;
    let (connection, mut connection_rx) = tokio::sync::mpsc::unbounded_channel();
    let dispatch_id = manager
        .reply_routes()
        .register(
            "central-request",
            &connection,
            desk_signal_facade::model::signal::SignalingType::FileRecoveryManaged,
            "worker-lost".into(),
        )
        .unwrap();
    manager
        .send_to_worker(ServiceToWorker::ManageFileRecovery(
            desk_ipc_protocol::message::FileRecoveryRequestPayload {
                request_id: dispatch_id.clone(),
                connection_id: None,
                authority: "a".repeat(64),
                actor_id: "7".into(),
                device_id: "device".into(),
                request: desk_agent_protocol::file_recovery::FileRecoveryRequest {
                    expected_authority: None,
                    expected_os_user: None,
                    command: desk_agent_protocol::file_recovery::FileRecoveryCommand::RetryCleanup,
                },
            },
        ))
        .await
        .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(ServiceToWorker::ManageFileRecovery(_))
    ));
    let policy = desk_ipc_protocol::message::ComputerUseLocalPolicyPayload {
        allow_screen: false,
        allow_logs: true,
        enabled: false,
        browser_semantic: false,
        communication_handoff: false,
        communication_send: false,
        observe: false,
        office_semantic: false,
        iwork_semantic: false,
        generic_semantic_ui: false,
        raw_input_fallback: false,
        operation_id: String::new(),
        revision: 1,
        allowed_application_paths: vec![],
    };
    assert!(
        manager
            .publish_local_policy(policy, Duration::from_millis(20))
            .await
            .is_err()
    );
    assert_eq!(connection_rx.try_recv().unwrap(), "worker-lost");
    assert!(connection_rx.try_recv().is_err());
    assert_eq!(
        retired.try_recv().unwrap(),
        RetiredWorker {
            worker_key: None,
            incarnation
        }
    );
    assert!(retired.try_recv().is_err());
    assert!(manager.reply_routes().take(&dispatch_id).is_none());
}

use desk_signal_facade::model::policy_snapshot::PolicyGenerations;

/// A bare manager, with no worker installed. Nothing here publishes; these
/// tests are about the answer coming back.
fn test_manager() -> (WorkerManager, WorkerMessageReceiver) {
    let settings = web::Data::from(Arc::new(crate::model::settings::SharedSettings::from(
        crate::model::settings::Settings::default(),
    )));
    WorkerManager::new(settings, PcRegistry::new())
}

/// A worker confirming a policy needs nothing further, and the sequence it
/// confirmed is what the daemon then believes is in force.
#[tokio::test]
async fn a_confirmed_policy_asks_for_nothing() {
    let (manager, _worker_rx) = test_manager();

    let resync_wanted = manager
        .note_policy_applied(&SecurityPolicyAppliedPayload {
            operation_id: "op-1".into(),
            outcome: PolicyApplyOutcome::Applied {
                seq: 7,
                generations: PolicyGenerations::default(),
            },
        })
        .await;

    assert!(!resync_wanted);
    assert_eq!(manager.policy_applied_seq(), 7);
}

/// A worker that could not reconcile a policy has tightened locally and cannot
/// leave that state on its own: the tightening moved its own sequence past the
/// daemon's, so every policy the daemon already holds reads as stale to it.
/// Saying so upwards is what gets the policy republished. Without it the worker
/// keeps prompting for capabilities the operator has already allowed and
/// nothing on the host explains why.
#[tokio::test]
async fn a_worker_that_cannot_reconcile_asks_to_be_resynchronized() {
    let (manager, _worker_rx) = test_manager();

    let resync_wanted = manager
        .note_policy_applied(&SecurityPolicyAppliedPayload {
            operation_id: "op-2".into(),
            outcome: PolicyApplyOutcome::NeedsResync { seq: 9 },
        })
        .await;

    assert!(resync_wanted);
    assert_eq!(
        manager.policy_applied_seq(),
        0,
        "a locally tightened policy is not one the daemon published, so nothing applied it",
    );
}

/// The waiter `publish_security_policy` parks on is released by either answer —
/// a worker that reports a contradiction has still answered, and leaving the
/// publisher to time out would report a live worker as unreachable.
#[tokio::test]
async fn either_answer_releases_the_publisher() {
    for outcome in [
        PolicyApplyOutcome::Applied {
            seq: 3,
            generations: PolicyGenerations::default(),
        },
        PolicyApplyOutcome::NeedsResync { seq: 3 },
    ] {
        let (manager, _worker_rx) = test_manager();
        let (tx, rx) = oneshot::channel();
        manager
            .policy_acks
            .lock()
            .unwrap()
            .insert("op-3".to_string(), tx);

        let _ = manager
            .note_policy_applied(&SecurityPolicyAppliedPayload {
                operation_id: "op-3".into(),
                outcome: outcome.clone(),
            })
            .await;

        assert_eq!(
            rx.await.expect("the publisher must be answered").outcome,
            outcome,
        );
        assert!(
            manager.policy_acks.lock().unwrap().is_empty(),
            "an answered operation must not stay in the waiting set",
        );
    }
}
