//! The same central action routing is used by OSS and Manager.
use super::*;
use desk_agent_protocol::computer_use::*;
use desk_agent_protocol::desktop_assistance::DesktopActionBinding;

fn desktop_binding() -> DesktopActionBinding {
    DesktopActionBinding {
        controller_connection_id: "conn-1".into(),
        connection_epoch: TEST_CONNECTION_EPOCH.into(),
        conversation_id: "chat".into(),
        control_revision: 1,
        mode_revision: 0,
    }
}

#[tokio::test]
async fn desktop_dispatch_requires_live_owner_pc_from_same_upstream_without_requiring_video() {
    use super::super::edge_exec::desktop_source_current;
    use crate::daemon::manager_credential_scope::CredentialFingerprint;
    use crate::daemon::pc_manager::{Admission, AdmissionOrigin};
    let (mut ctx, _socket) = make_ctx_with_rx().await;
    let binding = desktop_binding();
    ctx.file_recovery_authority = Some("test-center".into());
    seed_test_desktop_pc(&ctx, "conn-1").await;
    for origin in [
        AdmissionOrigin::Local,
        AdmissionOrigin::RemoteSignal,
        AdmissionOrigin::Manager(CredentialFingerprint::from_token("test")),
    ] {
        ctx.admission_origin = origin.clone();
        ctx.pc_registry
            .record_admission_with_origin("conn-1", Admission::OwnerFull, origin)
            .await;
        assert!(desktop_source_current(&ctx, &binding, false).await);
        assert!(!desktop_source_current(&ctx, &binding, true).await);
        let stale = DesktopActionBinding {
            connection_epoch: "old".into(),
            ..binding.clone()
        };
        assert!(!desktop_source_current(&ctx, &stale, false).await);
    }
    ctx.admission_origin = AdmissionOrigin::Local;
    assert!(!desktop_source_current(&ctx, &binding, false).await);
    ctx.pc_registry
        .record_admission("conn-1", Admission::Capped(Default::default()))
        .await;
    assert!(!desktop_source_current(&ctx, &binding, false).await);
    ctx.pc_registry
        .record_admission("conn-1", Admission::OwnerFull)
        .await;
    let pc = ctx.pc_registry.get("conn-1").await.unwrap();
    let state = pc.read().await.signaling_state.clone();
    state.write().await.purpose = RemoteSessionPurpose::FileManager;
    assert!(!desktop_source_current(&ctx, &binding, false).await);
    state.write().await.purpose = RemoteSessionPurpose::RemoteDesktop;
    ctx.file_recovery_authority = Some("foreign-center".into());
    assert!(!desktop_source_current(&ctx, &binding, false).await);
    ctx.file_recovery_authority = Some("test-center".into());
    assert!(desktop_source_current(&ctx, &binding, false).await);
    assert!(ctx.upstreams.end("conn-1", "test-center"));
    assert!(!desktop_source_current(&ctx, &binding, false).await);
}

#[tokio::test]
async fn desktop_dispatch_pins_the_agent_worker_even_with_other_ready_sessions() {
    use desk_ipc_protocol::message::{ComputerActionPlanPayload, DesktopTarget, WorkerKey};
    let (ctx, _output) = make_ctx_with_rx().await;
    let manager = &ctx.worker_mgr;
    manager.enable_session_targeting_for_test();
    let mut candidate = super::routing::agent_candidate("chosen", 1);
    let key = WorkerKey {
        session: candidate.session.clone(),
        desktop: DesktopTarget::LinuxSession,
    };
    manager.session_targets().upsert(candidate.clone());
    manager
        .session_targets()
        .upsert(super::routing::agent_candidate("other", 2));
    manager
        .bind_connection_target("conn-1", &candidate.session)
        .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    manager.install_resident_for_test(key, tx).await;
    let action = |desktop| {
        let mut plan = plan();
        plan.turn_scope = Some(ComputerActionTurnScope {
            desktop,
            conversation_id: "chat".into(),
            turn_id: "turn".into(),
            input_revision: 1,
            lease_token: 1,
        });
        ServiceToWorker::ComputerActionPlan(ComputerActionPlanPayload {
            request_id: "test".into(),
            connection_id: None,
            plan,
            file_recovery: None,
            turn_authority: Some("test-center".into()),
            ui_readback: crate::model::settings::DEFAULT_UI_READBACK,
        })
    };
    assert!(manager.send_to_central_worker(action(None)).await.is_err());
    manager
        .send_to_central_worker(action(Some(desktop_binding())))
        .await
        .unwrap();
    assert!(matches!(
        rx.try_recv().unwrap(),
        ServiceToWorker::ComputerActionPlan(_)
    ));
    candidate.agent_ready = false;
    manager.session_targets().upsert(candidate);
    assert!(
        manager
            .send_to_central_worker(action(Some(desktop_binding())))
            .await
            .is_err()
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn desktop_dispatch_after_pc_close_rejects_commands_and_ui_without_worker_handoff() {
    let (mut ctx, mut output) = make_ctx_with_rx().await;
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    ctx.worker_mgr.install_active_for_test(sender).await;
    ctx.file_recovery_authority = Some("test-center".into());
    ctx.pc_registry
        .record_admission("conn-1", crate::daemon::pc_manager::Admission::OwnerFull)
        .await;
    seed_test_desktop_pc(&ctx, "conn-1").await;
    ctx.pc_registry.remove("conn-1").await.unwrap();
    let mut action = plan();
    action.turn_scope = Some(ComputerActionTurnScope {
        desktop: Some(desktop_binding()),
        conversation_id: "chat".into(),
        turn_id: "turn".into(),
        input_revision: 1,
        lease_token: 1,
    });
    let mut stamp = dispatch_stamp(&action);
    stamp.session_id = Some("chat".into());
    ctx.inbound_authz = Some(stamp);
    handle_computer_action_inbound(&ctx, &dispatch(&action))
        .await
        .unwrap();
    let denied: ComputerActionCompleted = read_response(&mut output).get_data().unwrap();
    assert_eq!(
        denied.result,
        ComputerActionResultClass::DefinitelyNotStarted
    );
    assert!(denied.message.unwrap().contains("original desktop session"));

    ctx.exec_supported = true;
    ctx.settings.write().await.ai_policy.exec_enabled = true;
    ctx.inbound_authz = Some(super::exec_confirm::owner_authz_block());
    let template = super::exec_edge::operator_template();
    ctx.command_templates.replace(
        vec![template.clone()],
        desk_agent_protocol::command_template::COMMAND_TEMPLATE_SYNC_EPOCH,
        Some(1),
    );
    let mut command = super::exec_edge::operator_plan(&template, "exec");
    command.desktop = Some(desktop_binding());
    handle_edge_exec_request_inbound(&ctx, &super::exec_edge::edge_exec_model("exec", &command))
        .await
        .unwrap();
    let reply = super::exec_edge::read_edge_result(&mut output);
    assert!(
        matches!(reply.disposition, EdgeExecDisposition::DispatchFailedBeforeWorker { error }
        if error.message.contains("original desktop session"))
    );
    assert!(ctx.edge_exec_pending.lock().unwrap().is_empty());
    assert!(receiver.try_recv().is_err());
}

fn plan() -> SealedComputerActionPlan {
    use desk_agent_protocol::browser_control::*;
    let expiry =
        desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_mins(1));
    SealedComputerActionPlan {
        turn_scope: None,
        schema_version: COMPUTER_USE_SCHEMA_VERSION,
        work_id: "1".into(),
        action_request_id: "action-1".into(),
        execution_generation: "generation-1".into(),
        device_id: "host-client".into(),
        interactive_session_incarnation: "worker-1".into(),
        adapter: ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::BrowserExtension,
            version: "1".into(),
        },
        approval_id: "approval-1".into(),
        approved_actor_id: "7".into(),
        draft_hash: "a".repeat(64),
        expires_at: expiry.clone(),
        timeout_ms: 1000,
        actions: vec![ComputerActionStep {
            target: ObjectRef {
                token: "opaque".into(),
                snapshot_id: "snapshot-1".into(),
                object_kind: ObjectKind::BrowserSurface,
            },
            action: ComputerActionKind::Browser(BrowserActionRequest {
                schema_version: 1,
                call_id: "action-1".into(),
                action: BrowserAction::OpenPage {
                    target: BrowserNavigationTarget {
                        url: "https://example.com/".into(),
                        origin: BrowserOrigin {
                            kind: BrowserOriginKind::Https,
                            host_ascii: "example.com".into(),
                            port: 443,
                        },
                    },
                },
            }),
            before_summary: "No page".into(),
            after_intent: "Open page".into(),
            verification: "Read page".into(),
        }],
    }
}

mod lifecycle;
mod oss_observer;

fn dispatch_stamp(
    plan: &SealedComputerActionPlan,
) -> desk_agent_protocol::authz::AuthorizationBlock {
    desk_agent_protocol::authz::AuthorizationBlock {
        snapshot_input: None,
        file_recovery_registration: None,
        version: desk_agent_protocol::authz::AUTHORIZATION_BLOCK_VERSION,
        scope: AgentScope {
            granted: vec![plan.actions[0].action.required_capability()],
            expires_at: None,
            policy_name: None,
        },
        orchestrator_grants: vec!["browser.navigate".into()],
        max_risk: desk_agent_protocol::RiskLevel::High,
        actor: desk_agent_protocol::authz::AuthzActor { user_id: Some(7) },
        device: desk_agent_protocol::authz::AuthzDevice {
            device_id: Some(11),
        },
        request_id: plan.execution_generation.clone(),
        session_id: None,
        expires_at: Some(plan.expires_at.clone()),
        issuer: "manager".into(),
        audience: plan.device_id.clone(),
        signature: None,
        exec_admission_policy: desk_agent_protocol::authz::ExecAdmissionPolicy::OwnerInteractive,
    }
}

fn dispatch(plan: &SealedComputerActionPlan) -> SignalingModel {
    SignalingModel::new(
        &plan.execution_generation,
        SignalingType::DispatchComputerAction,
        None,
        None,
        Some(serde_json::to_value(plan).unwrap()),
        None,
    )
}

#[tokio::test]
async fn disabled_switch_rejects_new_computer_action_before_dispatch() {
    let (ctx, mut output) = make_ctx_with_rx().await;
    ctx.settings.write().await.ai_agent.enabled = false;
    let plan = plan();
    let dispatch = SignalingModel::new(
        &plan.execution_generation,
        SignalingType::DispatchComputerAction,
        None,
        None,
        Some(serde_json::to_value(&plan).unwrap()),
        None,
    );
    handle_computer_action_inbound(&ctx, &dispatch)
        .await
        .unwrap();
    let denied: SignalingModel = serde_json::from_str(&output.try_recv().unwrap()).unwrap();
    let completed: ComputerActionCompleted = denied.get_data().unwrap();
    assert_eq!(
        completed.result,
        ComputerActionResultClass::DefinitelyNotStarted
    );
}

#[tokio::test]
async fn central_computer_action_dispatches_without_peer_and_rejects_missing_worker_as_completed() {
    let (mut ctx, mut output) = make_ctx_with_rx().await;
    let plan = plan();
    plan.validate().unwrap();
    let model = SignalingModel::new(
        &plan.execution_generation,
        SignalingType::DispatchComputerAction,
        None,
        None,
        Some(serde_json::to_value(&plan).unwrap()),
        None,
    );
    // Missing authorization is a typed, definitely-not-started completion.
    handle_computer_action_inbound(&ctx, &model).await.unwrap();
    let read = |text: String| {
        let frame: SignalingModel = serde_json::from_str(&text).unwrap();
        assert_eq!(frame.signaling_type, SignalingType::ComputerActionCompleted);
        assert_eq!(frame.request_id, plan.execution_generation);
        assert!(frame.to_connection_id.is_none());
        let completed: ComputerActionCompleted = frame.get_data().unwrap();
        assert_eq!(
            completed.result,
            ComputerActionResultClass::DefinitelyNotStarted
        );
        assert_eq!(completed.action_request_id, plan.action_request_id);
        assert_eq!(completed.work_id, plan.work_id);
        assert!(completed.output.is_none());
    };
    read(output.try_recv().unwrap());
    ctx.inbound_authz = Some(dispatch_stamp(&plan));
    handle_computer_action_inbound(&ctx, &model).await.unwrap();
    read(output.try_recv().unwrap());
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    ctx.worker_mgr.install_active_for_test(sender).await;
    handle_computer_action_inbound(&ctx, &model).await.unwrap();
    let ServiceToWorker::ComputerActionPlan(payload) = receiver.try_recv().unwrap() else {
        panic!("action expected")
    };
    assert!(payload.connection_id.is_none());
    assert!(payload.turn_authority.is_none());
    assert_eq!(payload.plan, plan);
    assert!(output.try_recv().is_err());
    assert!(
        ctx.worker_mgr
            .reply_routes()
            .for_reply(
                &plan.execution_generation,
                SignalingType::ComputerActionCompleted,
                false
            )
            .is_some()
    );
    // Namespace binding is derived from both the live connection and the
    // central registration. Unmatched identities never reach the worker.
    ctx.file_recovery_authority = Some("a".repeat(64));
    for (authority, os_user, accepted) in [
        ("a".repeat(64), "501", true),
        ("b".repeat(64), "501", false),
        ("a".repeat(64), "", false),
        ("a".repeat(64), "501\n", false),
    ] {
        let authz = ctx.inbound_authz.as_mut().unwrap();
        authz.session_id = Some("conversation".into());
        authz.file_recovery_registration =
            Some(desk_agent_protocol::authz::FileRecoveryRegistration {
                execution_epoch: 7,
                authority,
                os_user: os_user.into(),
            });
        handle_computer_action_inbound(&ctx, &model).await.unwrap();
        let ServiceToWorker::ComputerActionPlan(payload) = receiver.try_recv().unwrap() else {
            panic!("action expected")
        };
        assert!(
            ctx.worker_mgr
                .reply_routes()
                .for_reply(
                    &plan.execution_generation,
                    SignalingType::ComputerActionCompleted,
                    false
                )
                .is_some()
        );
        assert_eq!(payload.file_recovery.is_some(), accepted);
        assert_eq!(payload.turn_authority, Some("a".repeat(64)));
        if let Some(binding) = payload.file_recovery {
            assert_eq!(binding.authority, "a".repeat(64));
            assert_eq!(binding.os_user, "501");
            assert_eq!(binding.execution_epoch, 7);
            assert_eq!(binding.conversation_id, "conversation");
        }
    }
    // A claimed turn must match the centrally authenticated conversation.
    let mut scoped = plan.clone();
    scoped.turn_scope = Some(ComputerActionTurnScope {
        desktop: None,
        conversation_id: "conversation".into(),
        turn_id: "turn".into(),
        input_revision: 2,
        lease_token: 3,
    });
    let scoped_model = SignalingModel::new(
        &scoped.execution_generation,
        SignalingType::DispatchComputerAction,
        None,
        None,
        Some(serde_json::to_value(&scoped).unwrap()),
        None,
    );
    for conversation in [None, Some("other"), Some("conversation")] {
        ctx.inbound_authz.as_mut().unwrap().session_id = conversation.map(str::to_owned);
        handle_computer_action_inbound(&ctx, &scoped_model)
            .await
            .unwrap();
        if conversation == Some("conversation") {
            let ServiceToWorker::ComputerActionPlan(payload) = receiver.try_recv().unwrap() else {
                panic!("action expected")
            };
            assert!(
                ctx.worker_mgr
                    .reply_routes()
                    .for_reply(
                        &plan.execution_generation,
                        SignalingType::ComputerActionCompleted,
                        false
                    )
                    .is_some()
            );
            assert_eq!(payload.plan.turn_scope, scoped.turn_scope);
            assert_eq!(payload.turn_authority, ctx.file_recovery_authority);
            assert!(output.try_recv().is_err());
        } else {
            read(output.try_recv().unwrap());
            assert!(receiver.try_recv().is_err());
        }
    }
    ctx.worker_mgr.enable_session_targeting_for_test();
    handle_computer_action_inbound(&ctx, &model).await.unwrap();
    read(output.try_recv().unwrap());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn central_stop_preserves_identity_without_renewing_action_authority() {
    use desk_agent_protocol::authz::*;
    for issuer in ["manager", "signal"] {
        let (mut ctx, mut output) = make_ctx_with_rx().await;
        ctx.host_control_hub
            .remote_access_gate()
            .initialize_from_store(crate::daemon::remote_access::RemoteAccessState::locked(
                2,
                "lock-1".into(),
                desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                false,
            ));
        let cancel = ComputerActionCancel {
            work_id: "1".into(),
            action_request_id: "action-1".into(),
            execution_generation: "generation-1".into(),
            reason: "owner stopped".into(),
        };
        let model = SignalingModel::new(
            "stop-1",
            SignalingType::CancelComputerAction,
            None,
            None,
            Some(serde_json::to_value(&cancel).unwrap()),
            None,
        );
        let stamp = AuthorizationBlock {
            snapshot_input: None,
            file_recovery_registration: None,
            version: AUTHORIZATION_BLOCK_VERSION,
            scope: AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            orchestrator_grants: vec![],
            max_risk: desk_agent_protocol::RiskLevel::Low,
            actor: AuthzActor { user_id: Some(7) },
            device: AuthzDevice {
                device_id: Some(11),
            },
            request_id: model.request_id.clone(),
            session_id: None,
            expires_at: Some(desk_utils::datetime::rfc3339(
                jiff::Timestamp::now() + jiff::SignedDuration::from_secs(10),
            )),
            issuer: issuer.into(),
            audience: "host-client".into(),
            signature: None,
            exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
        };
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let incarnation = ctx.worker_mgr.install_active_for_test(sender).await;
        assert!(ctx.worker_mgr.reply_routes().occupy(
            &cancel.execution_generation,
            ctx.connection_tx.as_ref().unwrap(),
            "lost".into()
        ));
        ctx.worker_mgr
            .reply_routes()
            .bind_worker(&cancel.execution_generation, None, incarnation);
        for case in ["missing", "actor", "request", "expired", "payload"] {
            ctx.inbound_authz = Some(stamp.clone());
            let mut malformed = model.clone();
            match case {
                "missing" => ctx.inbound_authz = None,
                "actor" => ctx.inbound_authz.as_mut().unwrap().actor.user_id = Some(0),
                "request" => ctx
                    .inbound_authz
                    .as_mut()
                    .unwrap()
                    .request_id
                    .push_str("-other"),
                "expired" => {
                    ctx.inbound_authz.as_mut().unwrap().expires_at =
                        Some(desk_utils::datetime::rfc3339(
                            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1),
                        ))
                }
                "payload" => {
                    malformed = SignalingModel::new(
                        "stop-1",
                        SignalingType::CancelComputerAction,
                        None,
                        None,
                        Some(serde_json::json!({})),
                        None,
                    )
                }
                _ => unreachable!(),
            }
            route(&malformed, &ctx).await.unwrap();
            let frame: SignalingModel = serde_json::from_str(&output.try_recv().unwrap()).unwrap();
            assert_eq!(
                frame.signaling_type,
                SignalingType::ComputerActionStateReported,
                "{case}"
            );
            assert_eq!(frame.request_id, model.request_id);
            assert_ne!(frame.response_state.unwrap().error_code, 0);
            assert!(receiver.try_recv().is_err());
        }
        ctx.inbound_authz = Some(stamp);
        route(&model, &ctx).await.unwrap();
        let ServiceToWorker::ComputerActionCancel(payload) = receiver.try_recv().unwrap() else {
            panic!("stop expected")
        };
        assert_eq!(payload.cancel, cancel);
        assert_eq!(payload.approved_actor_id, "7");
        assert_ne!(payload.request_id, model.request_id);
        assert_eq!(
            ctx.worker_mgr
                .reply_routes()
                .for_reply(
                    &payload.request_id,
                    SignalingType::ComputerActionStateReported,
                    false
                )
                .unwrap()
                .request_id,
            model.request_id
        );
        assert!(payload.connection_id.is_none());
        assert!(output.try_recv().is_err());
        let dispatch = SignalingModel::new(
            "dispatch-while-locked",
            SignalingType::DispatchComputerAction,
            None,
            None,
            Some(serde_json::to_value(plan()).unwrap()),
            None,
        );
        route(&dispatch, &ctx).await.unwrap();
        let denied: SignalingModel = serde_json::from_str(&output.try_recv().unwrap()).unwrap();
        assert_eq!(
            denied.signaling_type,
            SignalingType::ComputerActionCompleted
        );
        assert_eq!(
            denied.response_state.unwrap().error_code,
            DeskErrorCode::REMOTE_ACCESS_LOCKED.code()
        );
        assert!(receiver.try_recv().is_err());
        ctx.worker_mgr
            .reply_routes()
            .take(&cancel.execution_generation);
        ctx.worker_mgr.enable_session_targeting_for_test();
        route(&model, &ctx).await.unwrap();
        let frame: SignalingModel = serde_json::from_str(&output.try_recv().unwrap()).unwrap();
        assert_eq!(
            frame.signaling_type,
            SignalingType::ComputerActionStateReported
        );
        assert_eq!(frame.request_id, model.request_id);
        assert_ne!(frame.response_state.unwrap().error_code, 0);
        assert!(receiver.try_recv().is_err());
    }
}

#[tokio::test]
async fn stage_computer_action_payload_requires_authz_and_registers_central_reply() {
    use desk_agent_protocol::authz::*;
    let (mut ctx, mut output) = make_ctx_with_rx().await;
    ctx.settings.write().await.ai_agent.enabled = true;
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    ctx.worker_mgr.install_active_for_test(sender).await;

    let payload = desk_agent_protocol::computer_use::StageComputerActionPayload {
        work_id: "w1".into(),
        action_request_id: "act1".into(),
        execution_generation: "gen1".into(),
        payload_sha256: "a".repeat(64),
        total_bytes: 7,
        chunk_index: 0,
        total_chunks: 1,
        chunk_b64: "cGF5bG9hZA==".into(),
    };
    let model = SignalingModel::new(
        "stage-req-1",
        SignalingType::StageComputerActionPayload,
        None,
        None,
        Some(serde_json::to_value(&payload).unwrap()),
        None,
    );

    // Missing authz rejects immediately with ComputerActionPayloadStaged error.
    route(&model, &ctx).await.unwrap();
    let rejected: SignalingModel = serde_json::from_str(&output.try_recv().unwrap()).unwrap();
    assert_eq!(
        rejected.signaling_type,
        SignalingType::ComputerActionPayloadStaged
    );
    assert_eq!(rejected.request_id, "stage-req-1");
    assert_ne!(rejected.response_state.unwrap().error_code, 0);
    assert!(receiver.try_recv().is_err());

    // Authorized request forwards chunk to central worker and registers reply route.
    let stamp = AuthorizationBlock {
        snapshot_input: None,
        file_recovery_registration: None,
        version: AUTHORIZATION_BLOCK_VERSION,
        scope: AgentScope {
            granted: vec![desk_agent_protocol::Capability::SkillMaterializeBundleConfirmed],
            expires_at: None,
            policy_name: None,
        },
        orchestrator_grants: vec![],
        max_risk: desk_agent_protocol::RiskLevel::Low,
        actor: AuthzActor { user_id: Some(7) },
        device: AuthzDevice {
            device_id: Some(11),
        },
        request_id: "stage-req-1".into(),
        session_id: None,
        expires_at: Some(desk_utils::datetime::rfc3339(
            jiff::Timestamp::now() + jiff::SignedDuration::from_secs(10),
        )),
        issuer: "manager".into(),
        audience: "host-client".into(),
        signature: None,
        exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
    };
    ctx.inbound_authz = Some(stamp);
    route(&model, &ctx).await.unwrap();
    let ServiceToWorker::StageComputerActionPayload(ipc) = receiver.try_recv().unwrap() else {
        panic!("expected StageComputerActionPayload IPC")
    };
    assert_eq!(ipc.payload, payload);
    assert!(ipc.connection_id.is_none());
    assert_ne!(ipc.request_id, "stage-req-1");
    assert_eq!(
        ctx.worker_mgr
            .reply_routes()
            .for_reply(
                &ipc.request_id,
                SignalingType::ComputerActionPayloadStaged,
                false
            )
            .unwrap()
            .request_id,
        "stage-req-1"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn turn_status_reaches_only_original_worker_even_while_remote_access_is_locked() {
    use desk_agent_protocol::computer_turn::{
        ComputerActionTurnQuery, ComputerActionTurnState, ComputerActionTurnStatus,
    };
    let mut ctx = make_ctx().await;
    ctx.file_recovery_authority = Some("a".repeat(64));
    let (old_tx, mut old_rx) = tokio::sync::mpsc::unbounded_channel();
    let old_incarnation = ctx.worker_mgr.install_active_for_test(old_tx).await;
    let request = desk_ipc_protocol::message::ComputerTurnQueryPayload {
        request_id: uuid::Uuid::new_v4().to_string(),
        authority: "a".repeat(64),
        control_generation: 3,
        query: ComputerActionTurnQuery {
            actor_id: "7".into(),
            scope: ComputerActionTurnScope {
                desktop: None,
                conversation_id: "conversation".into(),
                turn_id: "turn".into(),
                input_revision: 1,
                lease_token: 2,
            },
        },
    };
    assert!(
        ctx.worker_mgr
            .register_turn_query(None, old_incarnation, &request)
            .await
    );
    let (new_tx, mut new_rx) = tokio::sync::mpsc::unbounded_channel();
    ctx.worker_mgr.install_active_for_test(new_tx).await;
    ctx.host_control_hub
        .remote_access_gate()
        .initialize_from_store(crate::daemon::remote_access::RemoteAccessState::locked(
            2,
            "lock".into(),
            desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            false,
        ));
    let status = ComputerActionTurnStatus {
        query: request.query.clone(),
        state: ComputerActionTurnState::Revoked,
    };
    let model = SignalingModel::success_response(
        &request.request_id,
        SignalingType::ComputerActionTurnStatus,
        None,
        None,
        Some(&status),
    )
    .unwrap();
    let wrong_source = RouterContext {
        file_recovery_authority: Some("b".repeat(64)),
        ..ctx.clone()
    };
    route(&model, &wrong_source).await.unwrap();
    assert!(old_rx.try_recv().is_err());
    route(&model, &ctx).await.unwrap();
    let ServiceToWorker::ComputerTurnStatus(received) = old_rx.try_recv().unwrap() else {
        panic!("status expected")
    };
    assert_eq!(received.request, request);
    assert!(new_rx.try_recv().is_err());
    route(&model, &ctx).await.unwrap();
    assert!(old_rx.try_recv().is_err());
}

#[tokio::test]
async fn queued_ui_readback_uses_only_the_local_snapshot_taken_at_dispatch() {
    use crate::model::settings::DEFAULT_UI_READBACK;
    use desk_ipc_protocol::message::UiReadbackTuning;

    let (mut ctx, _output) = make_ctx_with_rx().await;
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    ctx.worker_mgr.install_active_for_test(sender).await;
    let mut plan = plan();
    plan.adapter.kind = ComputerUseAdapterKind::WindowsUia;
    plan.actions[0].target.object_kind = ObjectKind::UiElement;
    plan.actions[0].action = ComputerActionKind::UiInApplication {
        application: ObjectRef {
            token: "app".into(),
            object_kind: ObjectKind::Application,
            ..plan.actions[0].target.clone()
        },
        action: UiSemanticAction::Focus,
    };
    ctx.inbound_authz = Some(dispatch_stamp(&plan));
    let mut injected = serde_json::to_value(&plan).unwrap();
    injected["ui_readback"] = serde_json::json!({
        "initial_delay_ms": 199, "retries": 4, "batch_budget_ms": 3000
    });
    let frame = SignalingModel::new(
        &plan.execution_generation,
        SignalingType::DispatchComputerAction,
        None,
        None,
        Some(injected),
        None,
    );
    handle_computer_action_inbound(&ctx, &frame).await.unwrap();
    {
        let mut s = ctx.settings.write().await;
        s.system.ui_readback_initial_delay_ms = Some(90);
        s.system.ui_readback_retries = Some(0);
        s.system.ui_readback_batch_budget_ms = Some(4000);
    }
    plan.execution_generation = "generation-2".into();
    ctx.inbound_authz = Some(dispatch_stamp(&plan));
    handle_computer_action_inbound(&ctx, &dispatch(&plan))
        .await
        .unwrap();

    for expected in [
        DEFAULT_UI_READBACK,
        UiReadbackTuning {
            initial_delay_ms: 90,
            retries: 0,
            ..DEFAULT_UI_READBACK
        },
    ] {
        let ServiceToWorker::ComputerActionPlan(payload) = receiver.try_recv().unwrap() else {
            panic!("action expected")
        };
        assert_eq!(payload.ui_readback, expected);
        assert_eq!(payload.plan.actions, plan.actions);
    }
}

#[tokio::test]
async fn desktop_interrupt_rejects_late_plans_after_worker_replacement() {
    use desk_agent_protocol::desktop_assistance::InterruptDesktopActionsPayload;
    use desk_ipc_protocol::message::{
        ComputerActionPlanPayload, ExecPlanPayload, ServiceToWorker, UiReadbackTuning,
    };
    let (ctx, _output) = make_ctx_with_rx().await;
    let manager = &ctx.worker_mgr;
    let (tx, mut original) = tokio::sync::mpsc::unbounded_channel();
    let incarnation = manager.install_active_for_test(tx).await;
    let binding = DesktopActionBinding {
        controller_connection_id: "ctrl".into(),
        connection_epoch: "e".into(),
        conversation_id: "chat".into(),
        mode_revision: 7,
        control_revision: 8,
    };
    let interrupt = InterruptDesktopActionsPayload {
        scope_only: false,
        binding: crate::desktop_interrupt::scoped("manager", &binding),
    };
    let target = manager.exec_worker_target_for_session(None).await.unwrap();
    let sender = manager.exec_target_sender(&target).await.unwrap();
    let command = |desktop| {
        let mut plan =
            super::exec_edge::operator_plan(&super::exec_edge::operator_template(), "exec");
        plan.desktop = desktop;
        ServiceToWorker::ExecPlan(ExecPlanPayload {
            desktop_authority: Some("manager".into()),
            request_id: "exec".into(),
            connection_id: None,
            plan,
            audit_source_request_id: None,
            file_recovery: None,
            secrets: Default::default(),
        })
    };
    let action = |desktop| {
        let mut plan = plan();
        plan.turn_scope = Some(ComputerActionTurnScope {
            desktop,
            conversation_id: "chat".into(),
            turn_id: "turn".into(),
            input_revision: 1,
            lease_token: 1,
        });
        ServiceToWorker::ComputerActionPlan(ComputerActionPlanPayload {
            request_id: "action".into(),
            connection_id: None,
            plan,
            file_recovery: None,
            turn_authority: Some("manager".into()),
            ui_readback: UiReadbackTuning {
                initial_delay_ms: 0,
                retries: 0,
                batch_budget_ms: 50,
            },
        })
    };
    let receive = async {
        let Some(ServiceToWorker::InterruptDesktopActions {
            request_id,
            interrupt: actual,
        }) = original.recv().await
        else {
            panic!("missing interrupt")
        };
        assert_eq!(
            actual.binding,
            crate::desktop_interrupt::scoped("manager", &binding)
        );
        manager.complete_desktop_interrupt(incarnation, "stale", false);
        manager.complete_desktop_interrupt(
            crate::daemon::worker_manager::WorkerIncarnation::for_test(999),
            &request_id,
            false,
        );
        manager.complete_desktop_interrupt(incarnation, &request_id, true);
    };
    let (ok, ()) = tokio::join!(manager.interrupt_desktop_actions(interrupt), receive);
    assert!(ok);
    assert!(sender.send(command(Some(binding.clone()))).is_err());
    let (tx, mut replacement) = tokio::sync::mpsc::unbounded_channel();
    manager.install_active_for_test(tx).await;
    let target = manager.exec_worker_target_for_session(None).await.unwrap();
    assert!(
        manager
            .send_to_exec_target(&target, command(Some(binding.clone())))
            .await
            .is_err()
    );
    assert!(
        manager
            .send_to_central_worker(action(Some(binding.clone())))
            .await
            .is_err()
    );
    assert!(replacement.try_recv().is_err());
    let mut other = action(Some(binding.clone()));
    if let ServiceToWorker::ComputerActionPlan(payload) = &mut other {
        payload.turn_authority = Some("local-signal".into());
    }
    manager.send_to_central_worker(other).await.unwrap();
    assert!(matches!(
        replacement.try_recv().unwrap(),
        ServiceToWorker::ComputerActionPlan(_)
    ));
    manager
        .send_to_exec_target(&target, command(None))
        .await
        .unwrap();
    assert!(matches!(
        replacement.try_recv().unwrap(),
        ServiceToWorker::ExecPlan(_)
    ));
    manager
        .send_to_central_worker(action(Some(DesktopActionBinding {
            control_revision: 9,
            ..binding
        })))
        .await
        .unwrap();
    assert!(matches!(
        replacement.try_recv().unwrap(),
        ServiceToWorker::ComputerActionPlan(_)
    ));
}
