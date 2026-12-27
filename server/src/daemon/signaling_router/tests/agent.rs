use super::*;

// ---- AI agent plane: two-phase parse + authz + routing ----

pub(super) fn invoke_agent_capability_model(raw: serde_json::Value) -> SignalingModel {
    SignalingModel::new(
        "req-ai-1",
        SignalingType::InvokeAgentCapability,
        Some("conn-1".to_string()),
        None,
        Some(raw),
        None,
    )
}

pub(super) fn read_outcome(rx: &mut TestUpstream) -> AgentOutcome {
    read_response(rx)
        .get_data::<AgentOutcome>()
        .expect("AgentCapabilityCompleted must carry an AgentOutcome")
}

/// A fully-known read request is accepted.
#[test]
fn two_phase_parse_accepts_known_read_kind() {
    let raw = serde_json::json!({
        "operation": {
            "risk_hint": null,
            "input": {
                "kind": "read_context",
                "params": { "kind": { "kind": "process_list", "params": {} } }
            }
        },
        "reason": null
    });
    assert!(validate_invoke_agent_capability_kinds(&raw).is_ok());
}

#[test]
fn two_phase_parse_accepts_read_only_computer_use_kinds() {
    for kind in ["desktop_session_inspect", "desktop_ui_inspect"] {
        let raw = serde_json::json!({
            "operation": {
                "input": {
                    "kind": "read_context",
                    "params": { "kind": { "kind": kind, "params": {} } }
                }
            }
        });
        assert!(
            validate_invoke_agent_capability_kinds(&raw).is_ok(),
            "{kind} must reach the typed read-only gate"
        );
    }
}

/// An unknown *outer* kind (newer control end) degrades to
/// `UnsupportedCapability`, never a serde parse error.
#[test]
fn two_phase_parse_rejects_unknown_outer_kind() {
    let raw = serde_json::json!({
        "operation": { "input": { "kind": "telepathy", "params": {} } }
    });
    let err = validate_invoke_agent_capability_kinds(&raw).expect_err("unknown outer kind");
    assert_eq!(err.kind, AgentErrorKind::UnsupportedCapability);
}

/// An unknown *inner* read kind is the case a single-pass (outer-only)
/// check would miss: it would slip through to the typed `from_value` and
/// hard-fail. The descent to `operation.input.params.kind.kind`
/// catches it as `UnsupportedCapability`.
#[test]
fn two_phase_parse_rejects_unknown_inner_read_kind() {
    let raw = serde_json::json!({
        "operation": {
            "input": {
                "kind": "read_context",
                "params": { "kind": { "kind": "quantum_state", "params": {} } }
            }
        }
    });
    let err = validate_invoke_agent_capability_kinds(&raw).expect_err("unknown inner kind");
    assert_eq!(err.kind, AgentErrorKind::UnsupportedCapability);
}

/// Authorization is a pure set-membership check: the granted scope
/// admits its capabilities and denies everything else. This is the
/// `PermissionDenied` mechanism a future policy engine narrows.
#[test]
fn authorize_respects_granted_set() {
    assert!(authorize(
        Capability::SystemListProcesses,
        &default_read_scope().granted
    ));
    assert!(!authorize(Capability::SystemListProcesses, &[]));
    assert!(!authorize(
        Capability::DesktopCaptureScreen,
        &[Capability::SystemReadInfo]
    ));
    assert!(authorize(
        Capability::DesktopInspectSession,
        &default_read_scope().granted
    ));
    assert!(authorize(
        Capability::DesktopInspectUi,
        &default_read_scope().granted
    ));
    assert!(!authorize(
        Capability::DocumentInspectFile,
        &default_read_scope().granted
    ));
    assert!(!authorize(
        Capability::DesktopRunUiActionsConfirmed,
        &default_read_scope().granted
    ));
}

/// Unknown read kind routed through the full handler emits an
/// outbound `AgentCapabilityCompleted(AgentOutcome::Err(UnsupportedCapability))`
/// and never forwards anything to the worker.
#[tokio::test]
async fn invoke_agent_capability_unknown_kind_emits_unsupported_outcome() {
    let (ctx, mut rx) = make_ctx_with_rx().await;
    let raw = serde_json::json!({
        "operation": {
            "input": {
                "kind": "read_context",
                "params": { "kind": { "kind": "quantum_state", "params": {} } }
            }
        },
        "reason": null
    });
    handle_invoke_agent_capability_inbound(&ctx, &invoke_agent_capability_model(raw))
        .await
        .unwrap();
    match read_outcome(&mut rx) {
        AgentOutcome::Err(e) => assert_eq!(e.kind, AgentErrorKind::UnsupportedCapability),
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn ai_agent_switch_rejects_new_capability_work_before_dispatch() {
    use desk_agent_protocol::{
        AgentOperation, ContextKind, OperationInput, ProcessListParams, ReadContextInput,
    };
    let (ctx, mut rx) = make_ctx_with_rx().await;
    ctx.settings.write().await.ai_agent.enabled = false;
    let raw = serde_json::to_value(AgentRequestData {
        operation: AgentOperation {
            risk_hint: None,
            input: OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::ProcessList(ProcessListParams::default()),
            }),
        },
        reason: None,
    })
    .unwrap();

    handle_invoke_agent_capability_inbound(&ctx, &invoke_agent_capability_model(raw))
        .await
        .unwrap();

    match read_outcome(&mut rx) {
        AgentOutcome::Err(error) => {
            assert_eq!(error.kind, AgentErrorKind::UnsupportedCapability);
            assert!(error.message.contains("disabled"));
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

/// `exec` parses cleanly but is not accepted by the generic capability route;
/// confirmed execution uses its dedicated preview/approval lifecycle instead.
#[tokio::test]
async fn invoke_agent_capability_exec_is_unsupported_on_the_generic_route() {
    let (ctx, mut rx) = make_ctx_with_rx().await;
    let raw = serde_json::json!({
        "operation": {
            "input": {
                "kind": "exec",
                "params": {
                    "target": { "type": "shell", "shell": "powershell" },
                    "command": "Get-Service",
                    "cwd": null,
                    "io_mode": { "type": "non_interactive" },
                    "timeout_ms": 1000,
                    "max_stdout_bytes": 1024,
                    "max_stderr_bytes": 1024,
                    "sandbox_mode": "unrestricted"
                }
            }
        },
        "reason": null
    });
    handle_invoke_agent_capability_inbound(&ctx, &invoke_agent_capability_model(raw))
        .await
        .unwrap();
    match read_outcome(&mut rx) {
        AgentOutcome::Err(e) => assert_eq!(e.kind, AgentErrorKind::UnsupportedCapability),
        other => panic!("unexpected outcome: {other:?}"),
    }
}

/// A valid read forwards a typed `ServiceToWorker::InvokeAgentCapability` with
/// every trusted field stamped server-side: `request_id` from the
/// signaling model, the actor injected (never self-reported by the
/// control end), and the connection correlated.
#[tokio::test]
async fn invoke_agent_capability_valid_forwards_with_server_injected_fields() {
    use desk_agent_protocol::{
        AgentOperation, ContextKind, OperationInput, ProcessListParams, ReadContextInput,
    };
    let ctx = make_ctx().await;
    let (ipc_tx, mut ipc_rx) = tokio::sync::mpsc::unbounded_channel::<ServiceToWorker>();
    ctx.worker_mgr.install_active_for_test(ipc_tx).await;
    ctx.settings.write().await.system.max_ancestor_depth = Some(7);

    let req = AgentRequestData {
        operation: AgentOperation {
            risk_hint: None,
            input: OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::ProcessList(ProcessListParams::default()),
            }),
        },
        reason: Some("diagnose cpu".to_string()),
    };
    let raw = serde_json::to_value(&req).unwrap();
    handle_invoke_agent_capability_inbound(&ctx, &invoke_agent_capability_model(raw))
        .await
        .unwrap();

    ctx.settings.write().await.system.max_ancestor_depth = Some(8);
    match ipc_rx
        .try_recv()
        .expect("worker should receive InvokeAgentCapability")
    {
        ServiceToWorker::InvokeAgentCapability(p) => {
            assert_eq!(p.request_id, "req-ai-1");
            assert_eq!(p.ui_ancestors.max_ancestor_depth, 7);
            assert_eq!(p.connection_id.as_deref(), Some("conn-1"));
            // request_id is re-stamped from the signaling model, not
            // trusted from the (absent) control-end value.
            assert_eq!(p.envelope.request_id.0, "req-ai-1");
            // actor is server-injected.
            assert_eq!(p.envelope.actor.actor_type, ActorType::System);
            // reason flows through to the audit metadata.
            assert_eq!(p.envelope.audit.reason.as_deref(), Some("diagnose cpu"));
        }
        other => panic!("unexpected IPC: {other:?}"),
    }
}

/// Provider credentials live on the central brain, so the edge no longer
/// blocks AI reads on a local "gateway configured" gate. A valid read on a
/// host with no worker proceeds past authorization (default local read scope)
/// and reports `TargetOffline` — not the removed "not configured" rejection.
#[tokio::test]
async fn invoke_agent_capability_without_local_gateway_proceeds_to_authorization() {
    use desk_agent_protocol::{
        AgentOperation, ContextKind, OperationInput, ProcessListParams, ReadContextInput,
    };
    let (ctx, mut rx) = make_ctx_with_rx().await;
    // Default settings: no local model config exists to configure anymore.
    let req = AgentRequestData {
        operation: AgentOperation {
            risk_hint: None,
            input: OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::ProcessList(ProcessListParams::default()),
            }),
        },
        reason: None,
    };
    let raw = serde_json::to_value(&req).unwrap();
    handle_invoke_agent_capability_inbound(&ctx, &invoke_agent_capability_model(raw))
        .await
        .unwrap();
    match read_outcome(&mut rx) {
        AgentOutcome::Err(e) => assert_eq!(e.kind, AgentErrorKind::TargetOffline),
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn controller_reads_recheck_scope_and_current_collection_policy_before_forwarding() {
    use super::exec_confirm::authz_block;
    let (mut ctx, mut rx) = make_ctx_with_rx().await;
    let (tx, mut ipc) = tokio::sync::mpsc::unbounded_channel();
    ctx.worker_mgr.install_active_for_test(tx).await;
    let frame = |kind: &str, params: serde_json::Value| {
        invoke_agent_capability_model(serde_json::json!({
            "operation": { "input": {
                "kind":"read_context",
                "params": {"kind":{"kind": kind, "params":params}}
            }}
        }))
    };
    let refused = |rx: &mut TestUpstream, kind| {
        let response = read_response(rx);
        assert_eq!(response.request_id, "req-ai-1");
        let AgentOutcome::Err(error) = response.get_data::<AgentOutcome>().unwrap() else {
            panic!("expected a read refusal")
        };
        assert_eq!(error.kind, kind);
    };
    for rejected in [
        frame("log_recent", serde_json::json!({})),
        frame(
            "desktop_ui_inspect",
            serde_json::json!({
                "max_depth": 1, "max_nodes": 4, "max_bytes": 1024, "wait": {"condition":"appeared"}
            }),
        ),
        frame(
            "desktop_ui_inspect",
            serde_json::json!({
                "max_depth": 1, "max_nodes": 4, "max_bytes": 1024, "allow_unfiltered":true,
                "retirement_candidates":[{"application":"untrusted"}]
            }),
        ),
    ] {
        handle_invoke_agent_capability_inbound(&ctx, &rejected)
            .await
            .unwrap();
        refused(&mut rx, AgentErrorKind::UnsupportedCapability);
        assert!(ipc.try_recv().is_err());
    }
    for (kind, capability) in [
        ("container_logs", Capability::SystemReadContainerLogs),
        ("container_inspect", Capability::SystemInspectContainer),
        ("screen_capture_current", Capability::DesktopCaptureScreen),
        ("container_list", Capability::SystemListContainers),
    ] {
        let request = frame(kind, serde_json::json!({"container_id":"sample"}));
        for allow in [false, true, false] {
            {
                let mut settings = ctx.settings.write().await;
                settings.collection_policy.allow_logs = allow;
                settings.collection_policy.allow_screen = !allow;
            }
            ctx.inbound_authz = Some(authz_block(
                vec![],
                vec![],
                desk_agent_protocol::RiskLevel::Low,
            ));
            handle_invoke_agent_capability_inbound(&ctx, &request)
                .await
                .unwrap();
            refused(&mut rx, AgentErrorKind::PermissionDenied);
            assert!(ipc.try_recv().is_err());
            ctx.inbound_authz = Some(authz_block(
                vec![capability],
                vec![],
                desk_agent_protocol::RiskLevel::Low,
            ));
            handle_invoke_agent_capability_inbound(&ctx, &request)
                .await
                .unwrap();
            let allowed = match capability {
                Capability::SystemListContainers => true,
                Capability::DesktopCaptureScreen => !allow,
                _ => allow,
            };
            if allowed {
                let ServiceToWorker::InvokeAgentCapability(read) = ipc.try_recv().unwrap() else {
                    panic!()
                };
                assert_eq!(read.request_id, "req-ai-1");
                assert_eq!(read.envelope.scope.granted, vec![capability]);
            } else {
                refused(&mut rx, AgentErrorKind::PermissionDenied);
                assert!(ipc.try_recv().is_err());
            }
        }
    }
}
