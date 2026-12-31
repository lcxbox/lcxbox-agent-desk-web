//! Host-internal desktop observation verification and active revocation frames.

use desk_agent_protocol::desktop_observation::{
    CollaborationAnnotationDenyReason as AnnotationDeny, CollaborationAnnotationDisplayedPayload,
    DesktopObservationDenyReason as Deny, DesktopObservationRevokeReason as Revoke,
    DesktopObservationStateChangedPayload, DesktopObservationVerifiedPayload,
    DesktopObservationVerifyPayload, DisplayCollaborationAnnotationPayload,
};
use desk_signal_facade::model::signal::{SignalingModel, SignalingResponseState, SignalingType};

use super::RouterContext;
use crate::model::settings::Settings;

pub(super) fn evaluate_policy(settings: &Settings) -> Result<(u64, u64), Deny> {
    if !settings.ai_agent.enabled {
        return Err(Deny::AiAgentDisabled);
    }
    if !settings.collection_policy.allow_screen {
        return Err(Deny::ScreenCaptureDisabled);
    }
    if !settings.computer_use.observation_enabled() {
        return Err(Deny::ObservationDisabled);
    }
    if !settings.computer_use.allowed_application_paths.is_empty() {
        return Err(Deny::ApplicationScopeRestricted);
    }
    Ok((settings.ai_agent.revision, settings.computer_use.revision))
}

fn send_verified(
    ctx: &RouterContext,
    request_id: &str,
    payload: DesktopObservationVerifiedPayload,
) {
    let Ok(data) = serde_json::to_value(payload) else {
        return;
    };
    let reply = SignalingModel::new(
        request_id,
        SignalingType::DesktopObservationVerified,
        None,
        None,
        Some(data),
        Some(SignalingResponseState::success()),
    );
    let Ok(text) = serde_json::to_string(&reply) else {
        return;
    };
    if let Some(identity) = ctx.file_recovery_authority.as_deref() {
        ctx.upstreams.to_central(identity, text);
    } else {
        ctx.upstreams.to_all(text);
    }
}

pub(crate) async fn emit_revocation_to_all(
    ctx: &RouterContext,
    reason: Revoke,
    controller_connection_id: Option<String>,
    connection_epoch: Option<String>,
) {
    if let Some(text) =
        build_revocation_frame(ctx, reason, controller_connection_id, connection_epoch).await
    {
        ctx.upstreams.to_all(text);
    }
}

pub(crate) async fn emit_revocation_to_central(
    ctx: &RouterContext,
    identity: &str,
    reason: Revoke,
    controller_connection_id: Option<String>,
    connection_epoch: Option<String>,
) {
    if let Some(text) =
        build_revocation_frame(ctx, reason, controller_connection_id, connection_epoch).await
    {
        ctx.upstreams.to_central(identity, text);
    }
}

async fn build_revocation_frame(
    ctx: &RouterContext,
    reason: Revoke,
    controller_connection_id: Option<String>,
    connection_epoch: Option<String>,
) -> Option<String> {
    let (ai_agent_revision, computer_use_revision) = {
        let settings = ctx.settings.read().await;
        (settings.ai_agent.revision, settings.computer_use.revision)
    };
    use std::sync::atomic::Ordering::SeqCst;
    let generation = ctx.pc_registry.observation_clock.fetch_add(1, SeqCst) + 1;
    if let Some(id) = controller_connection_id.as_deref() {
        if let Some(pc) = ctx.pc_registry.get(id).await {
            let pc = pc.read().await;
            if connection_epoch
                .as_ref()
                .is_none_or(|epoch| *epoch == pc.connection_epoch)
            {
                pc.observation_generation.fetch_max(generation, SeqCst);
            }
        }
    } else {
        ctx.pc_registry
            .observation_floor
            .fetch_max(generation, SeqCst);
    }
    let payload = DesktopObservationStateChangedPayload {
        revocation_generation: generation,
        controller_connection_id,
        connection_epoch,
        reason,
        ai_agent_revision,
        computer_use_revision,
    };
    let data = serde_json::to_value(payload).ok()?;
    let frame = SignalingModel::new(
        &uuid::Uuid::new_v4().to_string(),
        SignalingType::DesktopObservationStateChanged,
        None,
        None,
        Some(data),
        None,
    );
    serde_json::to_string(&frame).ok()
}

pub(super) async fn interrupt_actions(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), super::RouterError> {
    use desk_agent_protocol::desktop_assistance::{
        DesktopActionsInterruptedPayload, InterruptDesktopActionsPayload,
    };
    let mut applied = false;
    if model.from_connection_id.is_none()
        && let Some(authority) = ctx.file_recovery_authority.as_deref()
        && let Ok(mut payload) = model.get_data::<InterruptDesktopActionsPayload>()
        && ctx.inbound_authz.as_ref().is_some_and(|authz| {
            authz.session_id.as_ref() == Some(&payload.binding.conversation_id)
        })
        && matches!(
            ctx.pc_registry
                .verify_desktop_observation_session(
                    &payload.binding.controller_connection_id,
                    &payload.binding.connection_epoch,
                    &ctx.admission_origin
                )
                .await,
            Ok(_) | Err(Deny::NoActiveVideo | Deny::MediaPaused)
        )
    {
        payload.binding = crate::desktop_interrupt::scoped(authority, &payload.binding);
        applied = ctx.worker_mgr.interrupt_desktop_actions(payload).await;
    }
    let data = serde_json::to_value(DesktopActionsInterruptedPayload { applied }).ok();
    let msg = SignalingModel::new(
        &model.request_id,
        SignalingType::DesktopActionsInterrupted,
        None,
        None,
        data,
        Some(SignalingResponseState::success()),
    );
    if let Ok(text) = serde_json::to_string(&msg) {
        if let Some(identity) = ctx.file_recovery_authority.as_deref() {
            ctx.upstreams.to_central(identity, text)
        } else {
            ctx.upstreams.to_all(text)
        }
    }
    Ok(())
}

pub(super) async fn handle_verify_desktop_observation_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), super::RouterError> {
    let (ai_agent_revision, computer_use_revision, policy_result) = {
        let settings = ctx.settings.read().await;
        (
            settings.ai_agent.revision,
            settings.computer_use.revision,
            evaluate_policy(&settings),
        )
    };
    if model.from_connection_id.is_some() {
        send_verified(
            ctx,
            &model.request_id,
            DesktopObservationVerifiedPayload {
                revocation_generation: 0,
                allowed: false,
                reason: Some(Deny::InvalidSource),
                controller_connection_id: String::new(),
                connection_epoch: String::new(),
                ai_agent_revision,
                computer_use_revision,
                video_source_key: None,
            },
        );
        return Ok(());
    }
    let Ok(payload) = model.get_data::<DesktopObservationVerifyPayload>() else {
        send_verified(
            ctx,
            &model.request_id,
            DesktopObservationVerifiedPayload {
                revocation_generation: 0,
                allowed: false,
                reason: Some(Deny::InvalidSource),
                controller_connection_id: String::new(),
                connection_epoch: String::new(),
                ai_agent_revision,
                computer_use_revision,
                video_source_key: None,
            },
        );
        return Ok(());
    };
    use std::sync::atomic::Ordering::SeqCst;
    let mut generation = ctx.pc_registry.observation_floor.load(SeqCst);
    if let Some(pc) = ctx.pc_registry.get(&payload.controller_connection_id).await {
        generation = generation.max(pc.read().await.observation_generation.load(SeqCst));
    }
    let verified = if ctx.worker_mgr.is_secure_desktop_active() {
        Err(Deny::SecureDesktopActive)
    } else if policy_result == Err(Deny::AiAgentDisabled) {
        Err(Deny::AiAgentDisabled)
    } else {
        ctx.pc_registry
            .verify_desktop_observation_session(
                &payload.controller_connection_id,
                &payload.connection_epoch,
                &ctx.admission_origin,
            )
            .await
            .and_then(|key| policy_result.map(|_| key))
    };
    let (allowed, reason, video_source_key) = match verified {
        Ok(source_key) => (true, None, source_key),
        Err(reason) => (false, Some(reason), None),
    };
    send_verified(
        ctx,
        &model.request_id,
        DesktopObservationVerifiedPayload {
            revocation_generation: generation,
            allowed,
            reason,
            controller_connection_id: payload.controller_connection_id,
            connection_epoch: payload.connection_epoch,
            ai_agent_revision,
            computer_use_revision,
            video_source_key,
        },
    );
    Ok(())
}

/// Maximum lifetime accepted for one transient collaboration annotation overlay.
pub(super) const MAX_COLLABORATION_ANNOTATION_TTL_MS: u32 = 30_000;
/// Maximum number of annotation items in one frame.
pub(super) const MAX_COLLABORATION_ANNOTATIONS: usize = 32;

fn send_annotation_displayed(
    ctx: &RouterContext,
    request_id: &str,
    applied: bool,
    reason: Option<AnnotationDeny>,
) {
    let payload = CollaborationAnnotationDisplayedPayload { applied, reason };
    let Ok(data) = serde_json::to_value(payload) else {
        return;
    };
    let reply = SignalingModel::new(
        request_id,
        SignalingType::CollaborationAnnotationDisplayed,
        None,
        None,
        Some(data),
        Some(SignalingResponseState::success()),
    );
    let Ok(text) = serde_json::to_string(&reply) else {
        return;
    };
    if let Some(identity) = ctx.file_recovery_authority.as_deref() {
        ctx.upstreams.to_central(identity, text);
    } else {
        ctx.upstreams.to_all(text);
    }
}

/// Pure validation helper for a `DisplayCollaborationAnnotation` payload against
/// current policy and verified session source identity.
pub(super) fn validate_collaboration_annotation_payload(
    payload: &DisplayCollaborationAnnotationPayload,
    current_video_source_key: Option<&str>,
) -> Result<(), AnnotationDeny> {
    if payload.owner_user_id.trim().is_empty()
        || payload.controller_connection_id.trim().is_empty()
        || payload.connection_epoch.trim().is_empty()
        || payload.video_source_key.trim().is_empty()
        || payload.display_key.trim().is_empty()
    {
        return Err(AnnotationDeny::InvalidPayload);
    }
    if payload.ttl_ms == 0 || payload.ttl_ms > MAX_COLLABORATION_ANNOTATION_TTL_MS {
        return Err(AnnotationDeny::Expired);
    }
    if !payload.clear
        && (payload.annotations.is_empty()
            || payload.annotations.len() > MAX_COLLABORATION_ANNOTATIONS)
    {
        return Err(AnnotationDeny::InvalidPayload);
    }
    if payload.clear && !payload.annotations.is_empty() {
        return Err(AnnotationDeny::InvalidPayload);
    }
    if current_video_source_key != Some(payload.video_source_key.as_str()) {
        return Err(AnnotationDeny::VideoSourceChanged);
    }
    Ok(())
}

/// Forward a validated `DisplayCollaborationAnnotation` payload to the local
/// Tauri read-only overlay via the host-control hub. Strictly isolated from
/// whiteboard commands.
fn forward_validated_collaboration_annotation(
    ctx: &RouterContext,
    payload: DisplayCollaborationAnnotationPayload,
) {
    let _ = ctx.host_control_hub.send_command(
        crate::host_control::HostControlMessage::CollaborationAnnotationDisplay { payload },
    );
}

/// Handle `DisplayCollaborationAnnotation` (665) → `CollaborationAnnotationDisplayed` (666).
///
/// Strictly separated from the `accept_control`-exempt whiteboard overlay:
/// requires a central host-internal origin, active `OwnerFull` remote-desktop
/// session matching epoch and `video_source_key`, unlocked desktop, and enabled
/// observation policy.
pub(super) async fn handle_display_collaboration_annotation_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), super::RouterError> {
    if model.from_connection_id.is_some() {
        send_annotation_displayed(
            ctx,
            &model.request_id,
            false,
            Some(AnnotationDeny::InvalidSource),
        );
        return Ok(());
    }
    let Ok(payload) = model.get_data::<DisplayCollaborationAnnotationPayload>() else {
        send_annotation_displayed(
            ctx,
            &model.request_id,
            false,
            Some(AnnotationDeny::InvalidPayload),
        );
        return Ok(());
    };
    let policy_ok = {
        let settings = ctx.settings.read().await;
        evaluate_policy(&settings).is_ok()
    };
    if !policy_ok {
        send_annotation_displayed(
            ctx,
            &model.request_id,
            false,
            Some(AnnotationDeny::AnnotationsDisabled),
        );
        return Ok(());
    }
    if ctx.worker_mgr.is_secure_desktop_active() {
        send_annotation_displayed(
            ctx,
            &model.request_id,
            false,
            Some(AnnotationDeny::SecureDesktopActive),
        );
        return Ok(());
    }
    let current_source = match ctx
        .pc_registry
        .active_desktop_video_source(
            &payload.controller_connection_id,
            &payload.connection_epoch,
            &ctx.admission_origin,
        )
        .await
    {
        Ok(source) => source,
        Err(Deny::SessionNotFound) => {
            send_annotation_displayed(
                ctx,
                &model.request_id,
                false,
                Some(AnnotationDeny::SessionNotFound),
            );
            return Ok(());
        }
        Err(Deny::UpstreamMismatch) => {
            send_annotation_displayed(
                ctx,
                &model.request_id,
                false,
                Some(AnnotationDeny::UpstreamMismatch),
            );
            return Ok(());
        }
        Err(Deny::EpochMismatch) => {
            send_annotation_displayed(
                ctx,
                &model.request_id,
                false,
                Some(AnnotationDeny::EpochMismatch),
            );
            return Ok(());
        }
        Err(Deny::NotOwnerFull) => {
            send_annotation_displayed(
                ctx,
                &model.request_id,
                false,
                Some(AnnotationDeny::OwnerMismatch),
            );
            return Ok(());
        }
        Err(_) => {
            send_annotation_displayed(
                ctx,
                &model.request_id,
                false,
                Some(AnnotationDeny::AnnotationsDisabled),
            );
            return Ok(());
        }
    };
    if let Err(reason) =
        validate_collaboration_annotation_payload(&payload, current_source.as_deref())
    {
        send_annotation_displayed(ctx, &model.request_id, false, Some(reason));
        return Ok(());
    }
    forward_validated_collaboration_annotation(ctx, payload);
    send_annotation_displayed(ctx, &model.request_id, true, None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pc_manager::{Admission, AdmissionOrigin, PcRegistry};
    use crate::daemon::signaling_router::tests::make_ctx;
    use crate::daemon::upstreams::TestUpstream;
    use desk_signal_facade::model::signal::RemoteSessionPurpose;

    fn parse_verified(text: &str) -> (SignalingModel, DesktopObservationVerifiedPayload) {
        let model: SignalingModel = serde_json::from_str(text).unwrap();
        assert_eq!(
            model.signaling_type,
            SignalingType::DesktopObservationVerified
        );
        let payload: DesktopObservationVerifiedPayload = model.get_data().unwrap();
        (model, payload)
    }

    fn verify_frame(req_id: &str, from: Option<&str>, conn: &str, epoch: &str) -> SignalingModel {
        SignalingModel::new(
            req_id,
            SignalingType::VerifyDesktopObservation,
            from.map(str::to_string),
            None,
            Some(
                serde_json::to_value(DesktopObservationVerifyPayload {
                    controller_connection_id: conn.into(),
                    connection_epoch: epoch.into(),
                })
                .unwrap(),
            ),
            None,
        )
    }

    #[test]
    fn evaluate_policy_enforces_all_four_gates() {
        let mut settings = Settings::default();
        settings.ai_agent.enabled = true;
        settings.collection_policy.allow_screen = true;
        settings.computer_use.enabled = true;
        settings.computer_use.observe = true;
        settings.computer_use.allowed_application_paths.clear();
        assert!(evaluate_policy(&settings).is_ok());

        settings.ai_agent.enabled = false;
        assert_eq!(evaluate_policy(&settings), Err(Deny::AiAgentDisabled));
        settings.ai_agent.enabled = true;

        settings.collection_policy.allow_screen = false;
        assert_eq!(evaluate_policy(&settings), Err(Deny::ScreenCaptureDisabled));
        settings.collection_policy.allow_screen = true;

        settings.computer_use.observe = false;
        assert_eq!(evaluate_policy(&settings), Err(Deny::ObservationDisabled));
        settings.computer_use.observe = true;

        settings
            .computer_use
            .allowed_application_paths
            .push("/usr/bin/app".into());
        assert_eq!(
            evaluate_policy(&settings),
            Err(Deny::ApplicationScopeRestricted)
        );
    }

    #[tokio::test]
    async fn verifies_source_origin_owner_epoch_purpose_and_media_state() {
        let mut ctx = make_ctx().await;
        let mut link = TestUpstream::new(&ctx.upstreams, "central-a");
        ctx.file_recovery_authority = Some("central-a".into());
        ctx.admission_origin = AdmissionOrigin::RemoteSignal;
        {
            let mut s = ctx.settings.write().await;
            s.ai_agent.enabled = true;
            s.collection_policy.allow_screen = true;
            s.computer_use.enabled = true;
            s.computer_use.observe = true;
            s.computer_use.allowed_application_paths.clear();
        }

        // Control-end forged frame rejected.
        handle_verify_desktop_observation_inbound(
            &ctx,
            &verify_frame("r-forged", Some("browser-1"), "browser-1", "ep-1"),
        )
        .await
        .unwrap();
        let (m, p) = parse_verified(&link.try_recv().unwrap());
        assert_eq!(m.request_id, "r-forged");
        assert!(!p.allowed);
        assert_eq!(p.reason, Some(Deny::InvalidSource));

        // Capped session rejected.
        ctx.pc_registry
            .record_admission_with_origin(
                "capped-1",
                Admission::Capped(Default::default()),
                AdmissionOrigin::RemoteSignal,
            )
            .await;
        handle_verify_desktop_observation_inbound(
            &ctx,
            &verify_frame("r-capped", None, "capped-1", "ep-1"),
        )
        .await
        .unwrap();
        assert_eq!(
            parse_verified(&link.try_recv().unwrap()).1.reason,
            Some(Deny::NotOwnerFull)
        );

        // Upstream mismatch rejected.
        ctx.pc_registry
            .record_admission_with_origin(
                "other-origin",
                Admission::OwnerFull,
                AdmissionOrigin::Local,
            )
            .await;
        handle_verify_desktop_observation_inbound(
            &ctx,
            &verify_frame("r-origin", None, "other-origin", "ep-1"),
        )
        .await
        .unwrap();
        assert_eq!(
            parse_verified(&link.try_recv().unwrap()).1.reason,
            Some(Deny::UpstreamMismatch)
        );

        // OwnerFull session without active PC returns SessionNotFound.
        ctx.pc_registry
            .record_admission_with_origin(
                "owner-1",
                Admission::OwnerFull,
                AdmissionOrigin::RemoteSignal,
            )
            .await;
        let res = ctx
            .pc_registry
            .verify_desktop_observation_session("owner-1", "ep-1", &AdmissionOrigin::RemoteSignal)
            .await;
        assert_eq!(res, Err(Deny::SessionNotFound));

        // Revocation emits DesktopObservationStateChanged to all upstreams.
        emit_revocation_to_all(&ctx, Revoke::PolicyRevoked, None, None).await;
        let revoked: SignalingModel = serde_json::from_str(&link.try_recv().unwrap()).unwrap();
        assert_eq!(
            revoked.signaling_type,
            SignalingType::DesktopObservationStateChanged
        );
        let rp: DesktopObservationStateChangedPayload = revoked.get_data().unwrap();
        assert_eq!(rp.reason, Revoke::PolicyRevoked);
        assert!(rp.controller_connection_id.is_none());

        // Sanity check PcRegistry helper signature exists for tests referencing RemoteSessionPurpose.
        let _ = RemoteSessionPurpose::RemoteDesktop;
        let _: PcRegistry = ctx.pc_registry;
    }

    #[test]
    fn validates_collaboration_annotation_payload_binding_and_ttl() {
        use desk_agent_protocol::desktop_assistance::{
            DesktopAssistanceAnnotation, DesktopAssistanceAnnotationKind,
        };
        let valid = DisplayCollaborationAnnotationPayload {
            owner_user_id: "owner-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            video_source_key: "DXGI:DISPLAY1".into(),
            display_key: "primary".into(),
            source_generation: 3,
            ttl_ms: 5000,
            annotations: vec![DesktopAssistanceAnnotation {
                id: "a1".into(),
                order: 1,
                kind: DesktopAssistanceAnnotationKind::Box,
                label: "Click".into(),
                x: 10,
                y: 20,
                width: 50,
                height: 30,
            }],
            clear: false,
        };
        assert_eq!(
            validate_collaboration_annotation_payload(&valid, Some("DXGI:DISPLAY1")),
            Ok(())
        );
        assert_eq!(
            validate_collaboration_annotation_payload(&valid, Some("WGC:DISPLAY1")),
            Err(AnnotationDeny::VideoSourceChanged)
        );
        assert_eq!(
            validate_collaboration_annotation_payload(&valid, None),
            Err(AnnotationDeny::VideoSourceChanged)
        );

        let mut expired = valid.clone();
        expired.ttl_ms = 0;
        assert_eq!(
            validate_collaboration_annotation_payload(&expired, Some("DXGI:DISPLAY1")),
            Err(AnnotationDeny::Expired)
        );
        expired.ttl_ms = MAX_COLLABORATION_ANNOTATION_TTL_MS + 1;
        assert_eq!(
            validate_collaboration_annotation_payload(&expired, Some("DXGI:DISPLAY1")),
            Err(AnnotationDeny::Expired)
        );

        let mut clear_with_items = valid.clone();
        clear_with_items.clear = true;
        assert_eq!(
            validate_collaboration_annotation_payload(&clear_with_items, Some("DXGI:DISPLAY1")),
            Err(AnnotationDeny::InvalidPayload)
        );
    }

    #[tokio::test]
    async fn forwards_validated_annotation_via_host_control_hub_and_rejects_unverified() {
        use crate::host_control::HostControlMessage;
        let mut ctx = make_ctx().await;
        let mut link = TestUpstream::new(&ctx.upstreams, "central-a");
        ctx.file_recovery_authority = Some("central-a".into());
        ctx.admission_origin = AdmissionOrigin::RemoteSignal;
        let mut hub_rx = ctx.host_control_hub.subscribe_outbound();
        {
            let mut s = ctx.settings.write().await;
            s.ai_agent.enabled = true;
            s.collection_policy.allow_screen = true;
            s.computer_use.enabled = true;
            s.computer_use.observe = true;
            s.computer_use.allowed_application_paths.clear();
        }

        let payload = DisplayCollaborationAnnotationPayload {
            owner_user_id: "owner-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            video_source_key: "DXGI:DISPLAY1".into(),
            display_key: "primary".into(),
            source_generation: 1,
            ttl_ms: 5000,
            annotations: Vec::new(),
            clear: true,
        };

        // Forged control-end frame must be rejected and never forwarded.
        let forged = SignalingModel::new(
            "r-ann-forged",
            SignalingType::DisplayCollaborationAnnotation,
            Some("browser-1".into()),
            None,
            Some(serde_json::to_value(&payload).unwrap()),
            None,
        );
        handle_display_collaboration_annotation_inbound(&ctx, &forged)
            .await
            .unwrap();
        let reply: SignalingModel = serde_json::from_str(&link.try_recv().unwrap()).unwrap();
        assert_eq!(
            reply.signaling_type,
            SignalingType::CollaborationAnnotationDisplayed
        );
        let rp: CollaborationAnnotationDisplayedPayload = reply.get_data().unwrap();
        assert!(!rp.applied);
        assert_eq!(rp.reason, Some(AnnotationDeny::InvalidSource));
        assert!(hub_rx.try_recv().is_err());

        // Missing active session rejects with SessionNotFound and does not forward.
        let missing = SignalingModel::new(
            "r-ann-missing",
            SignalingType::DisplayCollaborationAnnotation,
            None,
            None,
            Some(serde_json::to_value(&payload).unwrap()),
            None,
        );
        handle_display_collaboration_annotation_inbound(&ctx, &missing)
            .await
            .unwrap();
        let reply: SignalingModel = serde_json::from_str(&link.try_recv().unwrap()).unwrap();
        let rp: CollaborationAnnotationDisplayedPayload = reply.get_data().unwrap();
        assert!(!rp.applied);
        assert_eq!(rp.reason, Some(AnnotationDeny::SessionNotFound));
        assert!(hub_rx.try_recv().is_err());

        // Validated payloads forward through the host-control hub as isolated
        // CollaborationAnnotationDisplay messages (never Whiteboard*).
        forward_validated_collaboration_annotation(&ctx, payload.clone());
        match hub_rx.try_recv().unwrap() {
            HostControlMessage::CollaborationAnnotationDisplay { payload: sent } => {
                assert_eq!(sent, payload);
            }
            other => panic!("unexpected hub message: {other:?}"),
        }
    }

    #[tokio::test]
    async fn emits_sensitive_content_detected_revocation_on_664() {
        let ctx = make_ctx().await;
        let mut link = TestUpstream::new(&ctx.upstreams, "central-a");
        emit_revocation_to_all(
            &ctx,
            Revoke::SensitiveContentDetected,
            Some("ctrl-1".into()),
            Some("ep-1".into()),
        )
        .await;
        let frame: SignalingModel = serde_json::from_str(&link.try_recv().unwrap()).unwrap();
        assert_eq!(
            frame.signaling_type,
            SignalingType::DesktopObservationStateChanged
        );
        let payload: DesktopObservationStateChangedPayload = frame.get_data().unwrap();
        assert_eq!(payload.reason, Revoke::SensitiveContentDetected);
        assert_eq!(payload.controller_connection_id.as_deref(), Some("ctrl-1"));
        assert!(payload.revocation_generation > 0);
        emit_revocation_to_all(&ctx, Revoke::PolicyRevoked, None, None).await;
        let next: SignalingModel = serde_json::from_str(&link.try_recv().unwrap()).unwrap();
        let next: DesktopObservationStateChangedPayload = next.get_data().unwrap();
        assert!(next.revocation_generation > payload.revocation_generation);
        assert_eq!(
            ctx.pc_registry
                .observation_floor
                .load(std::sync::atomic::Ordering::SeqCst),
            next.revocation_generation
        );
    }

    #[test]
    fn video_source_key_detects_backend_display_and_empty_transitions() {
        use crate::daemon::pc_manager::video_source_key_from_settings;
        use desk_signal_facade::model::desk_settings::DeskSettings;

        let mut s = DeskSettings {
            video_device_name: String::new(),
            ..Default::default()
        };
        assert_eq!(video_source_key_from_settings(&s), None);

        s.video_device_name = "\\\\.\\DISPLAY1".into();
        s.image_capture = Some("DXGI".into());
        assert_eq!(
            video_source_key_from_settings(&s).as_deref(),
            Some("DXGI:\\\\.\\DISPLAY1")
        );

        s.image_capture = Some("WGC".into());
        assert_eq!(
            video_source_key_from_settings(&s).as_deref(),
            Some("WGC:\\\\.\\DISPLAY1")
        );

        s.video_device_name = "\\\\.\\DISPLAY2".into();
        assert_eq!(
            video_source_key_from_settings(&s).as_deref(),
            Some("WGC:\\\\.\\DISPLAY2")
        );
    }
}
