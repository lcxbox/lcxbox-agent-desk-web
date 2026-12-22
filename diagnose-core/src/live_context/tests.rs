use super::*;
use crate::context_attachment::AttachmentStaleReason;
use desk_agent_protocol::{
    AgentScope, Capability,
    computer_use::{ComputerUseContextReference, ObjectKind, ObjectRef},
};

fn readiness() -> ComputerUseReadiness {
    ComputerUseReadiness {
        schema_version: desk_agent_protocol::computer_use::COMPUTER_USE_SCHEMA_VERSION,
        revision: 1,
        observed_at: "2026-08-31T00:00:00Z".into(),
        expires_at: "2026-08-31T00:01:00Z".into(),
        server_api_version: 1,
        os: "macos".into(),
        interactive_user_home: None,
        interactive_session_incarnation: "worker-1".into(),
        local_ceiling_revision: 1,
        unattended_command_execution: false,
        exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
        exec_identity: desk_agent_protocol::exec::ExecIdentity {
            elevated: false,
            system: false,
            root: false,
        },
        capabilities: vec![],
        context_references: vec![],
    }
}

fn now() -> u64 {
    desk_utils::datetime::parse_rfc3339("2026-08-31T00:00:01Z")
        .map(desk_utils::datetime::unix_millis)
        .unwrap() as u64
}

fn destination() -> DestinationIdentity {
    DestinationIdentity::Model {
        connection_id: "model-connection".into(),
        connection_revision: 1,
        model_id: "model-1".into(),
        profile_revision: 1,
    }
}

fn build(
    ids: &[String],
    readiness: Option<&ComputerUseReadiness>,
    ready: bool,
) -> Result<ContextSelectionClaim, AgentError> {
    build_for_device(ids, readiness, ready, "device-1", "request-1")
}

fn build_for_device(
    ids: &[String],
    readiness: Option<&ComputerUseReadiness>,
    ready: bool,
    device_id: &str,
    request_id: &str,
) -> Result<ContextSelectionClaim, AgentError> {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let inventory = ids
        .iter()
        .map(|id| CapabilityAvailability {
            provider_id: registry
                .provider_for_capability(id)
                .map_or("unknown", |p| p.wire.provider_id.as_str())
                .into(),
            capability_id: id.clone(),
            tool_name: "inspect".into(),
            compiled: true,
            enabled: true,
            connected: ready,
            ready,
            reason: None,
        })
        .collect::<Vec<_>>();
    let mut nonce = 0;
    build_live_context(
        LiveContextBuild {
            registry: &registry,
            inventory: &inventory,
            readiness,
            selected_capability_ids: ids,
            request_id,
            actor_id: "owner-1",
            device_id,
            destination: &destination(),
            now_unix_ms: now(),
            skip_unready: false,
        },
        || {
            nonce += 1;
            format!("opaque-{request_id}-{nonce}")
        },
    )
}

/// A build where each selected ID's readiness is given individually.
fn build_with(
    ids: &[String],
    readiness: Option<&ComputerUseReadiness>,
    ready: impl Fn(&str) -> bool,
    skip_unready: bool,
) -> Result<ContextSelectionClaim, AgentError> {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let inventory = ids
        .iter()
        .map(|id| CapabilityAvailability {
            provider_id: registry
                .provider_for_capability(id)
                .map_or("unknown", |p| p.wire.provider_id.as_str())
                .into(),
            capability_id: id.clone(),
            tool_name: "inspect".into(),
            compiled: true,
            enabled: true,
            connected: ready(id),
            ready: ready(id),
            reason: None,
        })
        .collect::<Vec<_>>();
    let mut nonce = 0;
    build_live_context(
        LiveContextBuild {
            registry: &registry,
            inventory: &inventory,
            readiness,
            selected_capability_ids: ids,
            request_id: "resume-1",
            actor_id: "owner-1",
            device_id: "device-1",
            destination: &destination(),
            now_unix_ms: now(),
            skip_unready,
        },
        || {
            nonce += 1;
            format!("opaque-resume-{nonce}")
        },
    )
}

fn selection() -> ContextSelectionClaim {
    build(&["desktop.ui.inspect".into()], Some(&readiness()), true).unwrap()
}

fn session() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "run-1",
        "owner-1",
        "device-1",
        0,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-08-31T00:00:01Z",
    );
    session.adopt_client_metadata(Some("client-1"), AgentSessionSurface::AiAgent);
    session
}

#[test]
fn desktop_selection_has_no_reference_deadline_and_grants_no_authority() {
    let mut readiness = readiness();
    readiness.context_references = vec![ComputerUseContextReference {
        capability: Capability::DesktopUiInspect,
        object_ref: ObjectRef {
            token: "session".into(),
            snapshot_id: "worker".into(),
            object_kind: ObjectKind::DesktopSession,
            expires_at: String::new(),
        },
    }];
    let selection = build(&["desktop.ui.inspect".into()], Some(&readiness), true).unwrap();
    assert_eq!(selection.candidates[0].expires_at_unix_ms, u64::MAX);
    let mut session = session();
    reconcile_live_context(&mut session, "device-1", &selection).unwrap();
    assert!(session.scope_snapshot.granted.is_empty());
}

#[test]
fn live_metadata_keeps_original_destination_expiry_and_does_not_grant_tools() {
    let selection = selection();
    let mut session = session();
    assert!(reconcile_live_context(&mut session, "device-1", &selection).unwrap());
    let original = session.clone();
    assert!(!reconcile_live_context(&mut session, "device-1", &selection).unwrap());
    assert_eq!(session, original);
    assert_eq!(session.context_attachments.len(), 1);
    let attachment = &session.context_attachments[0];
    assert_eq!(
        attachment.envelope.allowed_destinations,
        vec![destination()]
    );
    assert_eq!(
        attachment.envelope.retention.expires_at_unix_ms,
        Some(attachment.expires_at_unix_ms)
    );
    assert!(matches!(
        attachment.envelope.content,
        ContentRef::EphemeralObservation { .. }
    ));
    assert!(session.scope_snapshot.granted.is_empty());
    assert_eq!(session.input_revision, 0);
    assert!(session.conversation.is_empty());
}

#[test]
fn live_metadata_preserves_the_selection_beyond_the_front_document_deadline() {
    let mut readiness = readiness();
    let reference_expiry = "2026-08-31T00:05:00Z";
    readiness.context_references = vec![ComputerUseContextReference {
        capability: Capability::PresentationLiveInspect,
        object_ref: ObjectRef {
            token: "keynote-token".into(),
            snapshot_id: "keynote-snapshot".into(),
            object_kind: ObjectKind::Slide,
            expires_at: reference_expiry.into(),
        },
    }];
    let selection = build(
        &[crate::ai_agent::PRESENTATION_LIVE_INSPECT_CAPABILITY_ID.into()],
        Some(&readiness),
        true,
    )
    .unwrap();

    let expiry = desk_utils::datetime::parse_rfc3339(reference_expiry)
        .map(desk_utils::datetime::unix_millis)
        .unwrap() as u64;
    assert!(selection.candidates[0].is_active_at(expiry + 1));
    assert_eq!(
        readiness.context_references[0].object_ref.expires_at,
        reference_expiry
    );
    assert!(
        selection.candidates[0].expires_at_unix_ms
            > desk_utils::datetime::parse_rfc3339(&readiness.expires_at)
                .map(desk_utils::datetime::unix_millis)
                .unwrap() as u64
    );
}

#[test]
fn duplicate_candidate_cannot_bypass_subject_surface_kind_or_expiry_validation() {
    let mut session = session();
    let selection = selection();
    reconcile_live_context(&mut session, "device-1", &selection).unwrap();
    let original = session.clone();
    for change in ["actor", "device", "surface", "kind", "expiry", "selection"] {
        let mut changed = selection.clone();
        match change {
            "actor" => changed.candidates[0].actor_id = "another".into(),
            "device" => changed.candidates[0].device_id = "another".into(),
            "surface" => changed.candidates[0].surface = AgentSessionSurface::Unknown,
            "kind" => changed.candidates[0].kind = ContextAttachmentKind::TerminalSessionRef,
            "expiry" => changed.now_unix_ms = changed.candidates[0].expires_at_unix_ms,
            "selection" => changed.selected_capability_ids.clear(),
            _ => unreachable!(),
        }
        assert!(
            reconcile_live_context(&mut session, "device-1", &changed).is_err(),
            "{change}"
        );
        assert_eq!(session, original, "{change}");
    }
}

#[test]
fn empty_selection_removes_live_context_without_touching_object_attachments() {
    let mut session = session();
    let selection = selection();
    reconcile_live_context(&mut session, "device-1", &selection).unwrap();
    let mut terminal = session.context_attachments[0].clone();
    terminal.attachment_id = "terminal-1".into();
    terminal.kind = ContextAttachmentKind::TerminalSessionRef;
    session.context_attachments.push(terminal.clone());
    let cleared = build(&[], None, false).unwrap();
    assert!(reconcile_live_context(&mut session, "device-1", &cleared).unwrap());
    assert!(matches!(
        session.context_attachments[0].state,
        AttachmentState::Stale { .. }
    ));
    assert_eq!(session.context_attachments[1], terminal);
}

#[test]
fn worker_change_replaces_live_metadata_without_rebinding_the_old_reference() {
    let mut session = session();
    reconcile_live_context(&mut session, "device-1", &selection()).unwrap();
    let original = session.context_attachments[0].clone();
    let mut current = readiness();
    current.interactive_session_incarnation = "worker-2".into();
    let mut next = build(&["desktop.ui.inspect".into()], Some(&current), true).unwrap();
    next.candidates[0].attachment_id = "replacement".into();
    next.candidates[0].client_request_id = "replacement-request".into();
    reconcile_live_context(&mut session, "device-1", &next).unwrap();
    assert_eq!(
        session.context_attachments[0].object_ref,
        original.object_ref
    );
    assert_eq!(
        session.context_attachments[0].state,
        AttachmentState::Stale {
            reason: AttachmentStaleReason::WorkerRespawned
        }
    );
    assert_eq!(
        session.context_attachments[1].object_ref.object_incarnation,
        "worker-2"
    );
}

#[test]
fn screen_is_ephemeral_and_invalid_or_unready_context_is_rejected() {
    let screen = build(
        &[crate::ai_agent::CURRENT_SCREEN_CAPABILITY_ID.into()],
        Some(&readiness()),
        true,
    )
    .unwrap();
    assert!(screen.candidates.is_empty());
    let ids = ["desktop.ui.inspect".into()];
    assert!(build(&ids, None, true).is_err());
    assert!(build(&ids, Some(&readiness()), false).is_err());
    let mut expired = readiness();
    expired.expires_at = "2026-08-31T00:00:00Z".into();
    assert!(build(&ids, Some(&expired), true).is_err());
    assert!(build(&["unrecognized".into()], Some(&readiness()), true).is_err());
}

/// Regression (UAC, on device 2026-11-21): a resume after a permission
/// decision rebuilt a selection with desktop reads that were not ready on the
/// secure desktop, failed here silently once a second and held the
/// conversation until the desktop came back. A resume skips unready reads
/// instead; an owner's own selection still fails.
#[test]
fn a_resume_skips_unready_reads_but_keeps_them_selected() {
    let ids = vec![
        "desktop.ui.inspect".to_string(),
        "desktop.session.inspect".to_string(),
    ];
    let session_unready = |id: &str| id != "desktop.session.inspect";
    assert!(build_with(&ids, Some(&readiness()), session_unready, false).is_err());

    let claim = build_with(&ids, Some(&readiness()), session_unready, true).unwrap();
    assert_eq!(claim.selected_capability_ids, ids);
    assert_eq!(claim.candidates.len(), 1);
    assert_eq!(
        claim.candidates[0].object_ref.source_capability_id,
        "desktop.ui.inspect"
    );
    assert_eq!(
        unready_selected_capabilities(
            &[CapabilityAvailability {
                provider_id: "p".into(),
                capability_id: "desktop.ui.inspect".into(),
                tool_name: "inspect".into(),
                compiled: true,
                enabled: true,
                connected: true,
                ready: true,
                reason: None,
            }],
            &ids
        ),
        vec!["desktop.session.inspect".to_string()]
    );

    // Nothing ready and no readiness at all: the resume still proceeds.
    let none = build_with(&ids, None, |_| false, true).unwrap();
    assert!(none.candidates.is_empty());
    assert_eq!(none.selected_capability_ids, ids);
}

/// The skipped read stays selected, so its attachment reads as unavailable
/// rather than detached by the owner, and comes back on a later turn.
#[test]
fn an_unready_read_in_a_resume_is_marked_unavailable_not_detached() {
    let mut session = session();
    reconcile_live_context(&mut session, "device-1", &selection()).unwrap();
    let ids = vec!["desktop.ui.inspect".to_string()];
    let during_uac = build_with(&ids, Some(&readiness()), |_| false, true).unwrap();
    assert!(reconcile_live_context(&mut session, "device-1", &during_uac).unwrap());
    assert_eq!(session.context_attachments.len(), 1);
    assert_eq!(
        session.context_attachments[0].state,
        AttachmentState::Stale {
            reason: AttachmentStaleReason::CapabilityUnavailable
        }
    );
}

#[test]
fn durable_selection_validation_rejects_screen_unknown_and_duplicate_ids() {
    use desk_agent_protocol::ai_agent::AiAgentContextUpdate;
    let mut update = AiAgentContextUpdate {
        conversation_target: desk_agent_protocol::ai_agent::AiAgentConversationTarget::FixedDevice,
        conversation_id: "client-1".into(),
        client_request_id: "request-1".into(),
        selected_capability_ids: vec![],
    };
    assert!(validate_durable_update(&update).is_ok());
    for ids in [
        vec![crate::ai_agent::CURRENT_SCREEN_CAPABILITY_ID.into()],
        vec!["unknown".into()],
        vec!["desktop.ui.inspect".into(), "desktop.ui.inspect".into()],
    ] {
        update.selected_capability_ids = ids;
        assert!(validate_durable_update(&update).is_err());
    }
}

#[test]
fn explicit_selection_for_a_changed_model_keeps_old_metadata_immutable() {
    let mut session = session();
    let mut next = selection();
    reconcile_live_context(&mut session, "device-1", &next).unwrap();
    let original = session.context_attachments[0].clone();
    next.candidates[0].attachment_id = "changed-model-context".into();
    next.candidates[0].client_request_id = "changed-model-request".into();
    next.candidates[0].envelope.allowed_destinations = vec![DestinationIdentity::Model {
        connection_id: "model-connection".into(),
        connection_revision: 2,
        model_id: "model-2".into(),
        profile_revision: 1,
    }];
    assert!(reconcile_live_context(&mut session, "device-1", &next).unwrap());
    assert_eq!(session.context_attachments.len(), 2);
    assert_eq!(
        session.context_attachments[0].object_ref,
        original.object_ref
    );
    assert_eq!(session.context_attachments[0].envelope, original.envelope);
    assert_eq!(
        session.context_attachments[0].state,
        AttachmentState::Stale {
            reason: AttachmentStaleReason::PolicyNarrowed
        }
    );
    assert_eq!(
        session.context_attachments[1].envelope.allowed_destinations,
        next.candidates[0].envelope.allowed_destinations
    );
}

#[test]
fn desktop_selection_without_context_references_survives_readiness_deadline() {
    let selection = build(
        &[
            "desktop.ui.inspect".into(),
            "desktop.session.inspect".into(),
        ],
        Some(&readiness()),
        true,
    )
    .unwrap();
    for object in &selection.candidates {
        assert_eq!(object.expires_at_unix_ms, u64::MAX);
        assert!(object.is_active_at(now() + 120_000));
        assert!(
            object
                .stale_reason_against(now() + 120_000, &selection.runtime_bindings)
                .is_none()
        );
        let mut changed = selection.runtime_bindings.clone();
        for binding in &mut changed {
            binding.object_incarnation = "another-desktop".into();
        }
        assert_eq!(
            object.stale_reason_against(now() + 120_000, &changed),
            Some(AttachmentStaleReason::WorkerRespawned)
        );
        assert!(
            crate::input_read_context::selected_object_attachment(
                &selection.candidates,
                &object.attachment_id,
                now()
            )
            .unwrap_err()
            .message
            .contains("selected_capability_ids")
        );
    }
}

#[test]
fn selectable_live_context_reconciles_only_the_source_device() {
    let mut conversation = session();
    conversation.device_id.clear();
    let first = selection();
    let second = build_for_device(
        &first.selected_capability_ids,
        Some(&readiness()),
        true,
        "device-2",
        "request-2",
    )
    .unwrap();
    assert!(reconcile_live_context(&mut conversation, "device-2", &first).is_err());
    assert!(conversation.context_attachments.is_empty());
    assert!(reconcile_live_context(&mut conversation, "device-1", &first).unwrap());
    assert!(reconcile_live_context(&mut conversation, "device-2", &second).unwrap());
    let clear = build_for_device(&[], None, false, "device-1", "request-3").unwrap();
    assert!(reconcile_live_context(&mut conversation, "device-1", &clear).unwrap());
    assert!(!conversation.context_attachments[0].is_active_at(now()));
    assert_eq!(conversation.context_attachments[1], second.candidates[0]);
    assert!(conversation.context_attachments[1].is_active_at(now()));
    assert!(conversation.scope_snapshot.granted.is_empty());
}
