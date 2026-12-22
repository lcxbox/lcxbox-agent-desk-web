use super::*;
use desk_agent_protocol::AgentScope;

fn destination() -> DestinationIdentity {
    DestinationIdentity::Model {
        connection_id: "model-connection".into(),
        connection_revision: 1,
        model_id: "configured-model".into(),
        profile_revision: 1,
    }
}

fn update(kind: ObjectKind) -> AiAgentObjectContextUpdate {
    let object_ref = ObjectRef {
        token: "opaque-ref".into(),
        snapshot_id: "generation-1".into(),
        object_kind: kind,
        expires_at: "2030-01-01T00:00:00Z".into(),
    };
    let operation = AiAgentObjectContextOperation::AttachWindow {
        object_ref,
        display_summary: "Selected window".into(),
    };
    AiAgentObjectContextUpdate {
        conversation_target: desk_agent_protocol::ai_agent::AiAgentConversationTarget::FixedDevice,
        conversation_id: "client-conversation".into(),
        client_request_id: "client-request".into(),
        operation,
    }
}

fn apply_fixed_mutation(
    session: &mut PersistedAgentSession,
    mutation: &ObjectContextMutation,
) -> Result<bool, AgentError> {
    apply_object_mutation(session, mutation, "11")
}

fn build(
    update: &AiAgentObjectContextUpdate,
    id: &str,
    now: u64,
) -> Result<ObjectContextMutation, AgentError> {
    let context = ObjectContextBuild {
        actor_id: "7",
        device_id: "11",
        destination: &destination(),
        now_unix_ms: now,
        attachment_id: id,
        observation_id: id,
    };
    build_object_context_mutation(update, context)
}

fn terminal_attachment(id: &str, now: u64) -> Result<ContextAttachment, AgentError> {
    build_read_attachment(
        "client-request",
        &ObjectRef {
            token: "opaque-ref".into(),
            snapshot_id: "generation-1".into(),
            object_kind: ObjectKind::TerminalOutput,
            expires_at: "2030-01-01T00:00:00Z".into(),
        },
        "Current terminal output",
        ObjectContextBuild {
            actor_id: "7",
            device_id: "11",
            destination: &destination(),
            now_unix_ms: now,
            attachment_id: id,
            observation_id: id,
        },
    )
}

fn attachment(kind: ObjectKind) -> ContextAttachment {
    if kind == ObjectKind::TerminalOutput {
        return terminal_attachment("attachment-1", 1).unwrap();
    }
    let ObjectContextMutation::Attach(attachment) =
        build(&update(kind), "attachment-1", 1).unwrap()
    else {
        panic!("expected attachment")
    };
    attachment
}

fn session() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "run-1",
        "7",
        "11",
        0,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-08-31T00:00:00Z",
    );
    session.adopt_client_metadata(Some("client-conversation"), AgentSessionSurface::AiAgent);
    session
}

#[test]
fn selections_keep_original_refs_bounds_destination_and_metadata_digest() {
    for (kind, expected_kind, max_bytes, max_objects) in [
        (
            ObjectKind::TerminalOutput,
            ContextAttachmentKind::TerminalSessionRef,
            32768,
            8,
        ),
        (
            ObjectKind::Window,
            ContextAttachmentKind::WindowSelection,
            CURRENT_SCREEN_MAX_OUTPUT_BYTES,
            1,
        ),
    ] {
        let value = attachment(kind);
        value.validate().unwrap();
        assert_eq!(value.kind, expected_kind);
        assert_eq!(
            value.bounds,
            AttachmentBounds {
                max_bytes,
                max_objects
            }
        );
        assert_eq!(value.envelope.allowed_destinations, vec![destination()]);
        assert_eq!(value.envelope.sensitivity, Sensitivity::Sensitive);
        assert_eq!(
            value.expires_at_unix_ms,
            if kind == ObjectKind::Window {
                u64::MAX
            } else {
                1_893_456_000_000 + 55 * 60_000
            }
        );
        assert_eq!(
            value.envelope.retention.expires_at_unix_ms,
            Some(value.expires_at_unix_ms)
        );
        let original: ObjectRef = serde_json::from_str(&value.object_ref.opaque_token).unwrap();
        assert_eq!(original.object_kind, kind);
        assert_eq!(original.token, "opaque-ref");
        assert_eq!(original.expires_at, "2030-01-01T00:00:00Z");
        let metadata = serde_json::to_vec(&serde_json::json!({ "provider_id": value.object_ref.source_provider_id, "capability_id": value.object_ref.source_capability_id, "object_ref": original, "display_summary": value.display_summary })).unwrap();
        assert_eq!(value.envelope.content.size_bytes(), metadata.len() as u64);
        assert!(
            matches!(value.envelope.content, ContentRef::EphemeralObservation { size_bytes, .. } if size_bytes == metadata.len() as u64)
        );
    }
}

#[test]
fn invalid_selection_never_builds_authority() {
    assert!(terminal_attachment("id", 1893456000000).is_err());
    assert!(terminal_attachment("id", 0).is_err());
    assert!(terminal_attachment("", 1).is_err());
    let mut request = update(ObjectKind::Window);
    let AiAgentObjectContextOperation::AttachWindow {
        display_summary, ..
    } = &mut request.operation
    else {
        unreachable!()
    };
    *display_summary = "x".repeat(513);
    assert!(build(&request, "id", 1).is_err());
    let AiAgentObjectContextOperation::AttachWindow {
        object_ref,
        display_summary,
    } = &mut request.operation
    else {
        unreachable!()
    };
    *display_summary = "file".into();
    object_ref.object_kind = ObjectKind::File;
    assert!(build(&request, "id", 1).is_err());
    let request = update(ObjectKind::Window);
    assert!(
        build_object_context_mutation(
            &request,
            ObjectContextBuild {
                actor_id: "7",
                device_id: "11",
                destination: &DestinationIdentity::LocalArtifact {
                    workspace_id: "workspace".into()
                },
                now_unix_ms: 1,
                attachment_id: "id",
                observation_id: "obs"
            }
        )
        .is_err()
    );
}

#[test]
fn replay_preserves_original_identity_and_never_reactivates_detached_selection() {
    let mut session = session();
    let request = update(ObjectKind::Window);
    assert!(apply_fixed_mutation(&mut session, &build(&request, "first", 1).unwrap()).unwrap());
    let original = session.context_attachments.clone();
    assert!(!apply_fixed_mutation(&mut session, &build(&request, "second", 2).unwrap()).unwrap());
    assert_eq!(session.context_attachments, original);
    assert!(
        apply_fixed_mutation(
            &mut session,
            &ObjectContextMutation::Detach {
                attachment_id: "first".into()
            }
        )
        .unwrap()
    );
    let detached = session.context_attachments.clone();
    assert!(!apply_fixed_mutation(&mut session, &build(&request, "third", 3).unwrap()).unwrap());
    assert_eq!(session.context_attachments, detached);
}

#[test]
fn duplicate_object_does_not_bypass_subject_or_request_conflict_checks() {
    let mut session = session();
    let original = attachment(ObjectKind::TerminalOutput);
    apply_fixed_mutation(
        &mut session,
        &ObjectContextMutation::Attach(original.clone()),
    )
    .unwrap();
    for alter in 0..5 {
        let mut changed = original.clone();
        match alter {
            0 => changed.actor_id = "8".into(),
            1 => changed.device_id = "12".into(),
            2 => changed.surface = AgentSessionSurface::Unknown,
            3 => changed.display_summary = "another selection".into(),
            _ => {
                if let DestinationIdentity::Model {
                    connection_revision,
                    ..
                } = &mut changed.envelope.allowed_destinations[0]
                {
                    *connection_revision = 2;
                }
            }
        }
        assert!(
            apply_fixed_mutation(&mut session, &ObjectContextMutation::Attach(changed)).is_err()
        );
        assert_eq!(session.context_attachments, vec![original.clone()]);
    }
}

#[test]
fn selecting_another_window_atomically_replaces_the_previous_focus() {
    let mut session = session();
    let first = attachment(ObjectKind::Window);
    apply_fixed_mutation(&mut session, &ObjectContextMutation::Attach(first.clone())).unwrap();
    session
        .begin_focus_epoch(1, [first.attachment_id.clone()])
        .unwrap();

    let mut request = update(ObjectKind::Window);
    request.client_request_id = "select-second-window".into();
    let AiAgentObjectContextOperation::AttachWindow { object_ref, .. } = &mut request.operation
    else {
        unreachable!()
    };
    object_ref.token = "second-window-ref".into();
    object_ref.snapshot_id = "generation-2".into();
    let ObjectContextMutation::Attach(second) = build(&request, "attachment-2", 2).unwrap() else {
        unreachable!()
    };

    assert!(
        apply_fixed_mutation(&mut session, &ObjectContextMutation::Attach(second.clone())).unwrap()
    );
    assert!(matches!(
        session.context_attachments[0].state,
        AttachmentState::Stale {
            reason: AttachmentStaleReason::ObjectChanged
        }
    ));
    assert!(matches!(
        session.context_attachments[1].state,
        AttachmentState::Active
    ));
    assert_eq!(
        session.focus_epoch.selected_attachment_ids,
        vec![second.attachment_id]
    );
}

#[test]
fn selectable_conversation_keeps_same_window_references_separate_by_device() {
    let mut session = session();
    session.device_id.clear();
    let a = attachment(ObjectKind::Window);
    let mut b = a.clone();
    b.device_id = "12".into();
    b.attachment_id = "window-b".into();
    b.client_request_id = "choose-window-b".into();
    b.envelope.envelope_id = "envelope-b".into();
    apply_object_mutation(
        &mut session,
        &ObjectContextMutation::Attach(a.clone()),
        "11",
    )
    .unwrap();
    apply_object_mutation(
        &mut session,
        &ObjectContextMutation::Attach(b.clone()),
        "12",
    )
    .unwrap();
    assert_eq!(session.context_attachments, vec![a.clone(), b.clone()]);
    let frozen = session.context_attachments.clone();
    assert!(
        session
            .refresh_context(&a.attachment_id, AttachmentStaleReason::ObjectChanged, b)
            .is_err()
    );
    let detach = ObjectContextMutation::Detach {
        attachment_id: a.attachment_id,
    };
    assert!(apply_object_mutation(&mut session, &detach, "12").is_err());
    assert!(apply_object_mutation(&mut session, &detach, "11").unwrap());
    assert!(
        crate::input_read_context::validate_current_device_objects(
            &session,
            &frozen,
            &destination(),
            2,
            "11",
        )
        .is_err()
    );
    crate::input_read_context::validate_current_device_objects(
        &session,
        &frozen,
        &destination(),
        2,
        "12",
    )
    .unwrap();
    assert!(matches!(
        session.context_attachments[1].state,
        AttachmentState::Active
    ));
}
