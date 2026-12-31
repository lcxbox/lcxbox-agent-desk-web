//! One-shot grants for command calls that need no approval, issued inside the
//! dispatch preparation transaction of the call they authorize.
use super::*;
use crate::config::connection::DatabaseTransaction;
use desk_agent_protocol::capability_grant::{
    CAPABILITY_GRANT_SCHEMA_VERSION, CapabilityGrant, CapabilityGrantIssuer, CapabilityGrantLimits,
    CapabilityGrantUsePolicy,
};
use desk_agent_protocol::exec::ApprovalExemption;

/// The grant id of the exempt call `call` (its server action id) in `run`.
/// Only that call's own preparation issues and selects this grant.
pub(crate) fn identity(run: &str, call: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(run.as_bytes());
    hash.update([0]);
    hash.update(call.as_bytes());
    format!("exempt-call-{:x}", hash.finalize())
}

fn invalid() -> DbErr {
    DbErr::Custom("invalid command approval exemption".into())
}

/// Issue the exemption grant of `request` on the locked authoritative
/// `session`. The session must hold the call's exemption record, which the
/// loop saved before dispatch. Issuing the same call again yields the same
/// row; replays return before reaching this path.
pub(super) async fn issue_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request: &PrepareCapabilityCall<'_>,
    exemption: ApprovalExemption,
) -> Result<(), DbErr> {
    if exemption == ApprovalExemption::CommandTemplate
        && !crate::desktop_assistance::allows_command_template_exemption_for_session(session, true)
    {
        return Err(invalid());
    }
    let call = &request.call;
    let recorded = session.unclosed_tool_call_ids().iter().any(|id| {
        desk_diagnose_core::native_ids::background_action(
            &session.conversation_id,
            request.turn_id,
            id,
        ) == request.call_id
            && session.command_exemption(id).is_some_and(|record| {
                record.exemption == exemption
                    && record.confirmation.canonical_input_digest_sha256
                        == call.canonical_input_digest_sha256
            })
    });
    if !recorded
        || session.actor_id != call.actor_id
        || session.input_revision != request.input_revision
        || request.require_grant()? != identity(&session.conversation_id, request.call_id)
    {
        return Err(invalid());
    }
    let grant = CapabilityGrant {
        schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
        grant_id: request.require_grant()?.into(),
        actor_id: call.actor_id.into(),
        run_id: call.run_id.into(),
        input_revision: call.input_revision,
        surface: call.surface,
        target_device_id: call.target_device_id.into(),
        target_session_id: call.target_session_id.map(str::to_owned),
        provider_id: call.provider_id.into(),
        capability_id: call.capability_id.into(),
        tool_name: call.tool_name.into(),
        tool_schema_version: call.tool_schema_version,
        effect: call.effect,
        risk_tier: call.risk_tier,
        resource_scope: call.resource_scope.to_vec(),
        operation_scope: call.operation_scope.to_vec(),
        export_destinations: call.export_destinations.to_vec(),
        allowed_envelope_ids: call.envelope_ids.to_vec(),
        use_policy: CapabilityGrantUsePolicy::OneShotExact,
        canonical_input_digest_sha256: Some(call.canonical_input_digest_sha256.into()),
        issued_by: CapabilityGrantIssuer::ApprovalExemption(exemption),
        issued_at_unix_ms: call.now_unix_ms,
        remaining_uses: 1,
        limits: CapabilityGrantLimits {
            max_calls: 1,
            max_bytes_per_call: call.byte_count.max(1),
            max_items_per_call: call.item_count.max(1),
        },
        policy_revision: call.policy_revision,
        readiness_revision: call.readiness_revision,
        revoked_at_unix_ms: None,
        revoked_reason: None,
    };
    desk_diagnose_core::future::boxed(|| async {
        SignalCapabilityGrantStore::issue_on(txn, &grant).await
    })
    .await?;
    Ok(())
}
