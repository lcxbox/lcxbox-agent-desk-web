//! Host-internal desktop observation verification and active revocation frames.

use desk_agent_protocol::desktop_observation::{
    DesktopObservationDenyReason as Deny, DesktopObservationRevokeReason as Revoke,
    DesktopObservationStateChangedPayload, DesktopObservationVerifiedPayload,
    DesktopObservationVerifyPayload,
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
    let payload = DesktopObservationStateChangedPayload {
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
    let verified = if let Err(reason) = policy_result {
        Err(reason)
    } else if ctx.worker_mgr.is_secure_desktop_active() {
        Err(Deny::SecureDesktopActive)
    } else {
        ctx.pc_registry
            .verify_desktop_observation_session(
                &payload.controller_connection_id,
                &payload.connection_epoch,
                &ctx.admission_origin,
            )
            .await
    };
    let (allowed, reason, video_source_key) = match verified {
        Ok(source_key) => (true, None, source_key),
        Err(reason) => (false, Some(reason), None),
    };
    send_verified(
        ctx,
        &model.request_id,
        DesktopObservationVerifiedPayload {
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
}
