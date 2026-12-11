//! Per-call read grants for tools covered by an approved conversation
//! directory scope, issued inside the dispatch preparation transaction.
use super::*;
use crate::config::connection::DatabaseTransaction;
use desk_agent_protocol::capability_grant::{
    CAPABILITY_GRANT_SCHEMA_VERSION, CapabilityGrant, CapabilityGrantIssuer,
    CapabilityGrantUsePolicy, DirectoryScopeGrantProvenance,
};
use desk_agent_protocol::capability_provider::ProductSurface;

/// How long a per-call directory-scope grant stays usable after preparation.
const DIRECTORY_SCOPE_GRANT_TTL_MS: u64 = 120_000;

/// Deterministic grant id for one directory-scoped read call inside `run`.
pub(crate) fn identity(run: &str, call: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(run.as_bytes());
    hash.update([0]);
    hash.update(call.as_bytes());
    format!("dir-scope-{:x}", hash.finalize())
}

fn invalid() -> DbErr {
    DbErr::Custom("conversation directory consent is unavailable for this read".into())
}

/// Issues the per-call `DirectoryScope` grant on the locked authoritative
/// `session` after verifying the live approved directory consent.
pub(super) async fn issue_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request: &PrepareCapabilityCall<'_>,
    expected: &DirectoryScopeGrantProvenance,
    registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
) -> Result<(), DbErr> {
    let call = &request.call;
    if session.actor_id != call.actor_id
        || session.input_revision != request.input_revision
        || request.grant_id != identity(&session.conversation_id, request.call_id)
        || !matches!(call.surface, ProductSurface::OssPersonalOwner)
        || !desk_diagnose_core::file_model_input::is_directory_tree_read(call.tool_name)
    {
        return Err(invalid());
    }
    let descriptor = registry
        .capability_for_tool(call.tool_name)
        .ok_or_else(invalid)?;
    let limits =
        desk_diagnose_core::provider_preflight::read::limits::descriptor_limits(descriptor);
    let subject = session
        .file_scope_subject(
            &session.actor_id,
            call.target_device_id,
            &session.conversation_id,
        )
        .map_err(|_| invalid())?;
    let (rev, consent_source, _) = session
        .file_scope
        .live_approved_directory_authority(
            &subject,
            expected.file_scope_revision,
            &expected.directory_request_id,
            call.now_unix_ms,
        )
        .map_err(|_| invalid())?;
    if consent_source != expected.consent_source || rev < expected.file_scope_revision {
        return Err(invalid());
    }
    let grant = CapabilityGrant {
        schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
        grant_id: request.grant_id.into(),
        actor_id: call.actor_id.into(),
        run_id: call.run_id.into(),
        input_revision: call.input_revision,
        surface: call.surface,
        target_device_id: call.target_device_id.into(),
        target_session_id: None,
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
        use_policy: CapabilityGrantUsePolicy::Reusable,
        canonical_input_digest_sha256: Some(call.canonical_input_digest_sha256.into()),
        issued_by: CapabilityGrantIssuer::DirectoryScope(DirectoryScopeGrantProvenance {
            directory_request_id: expected.directory_request_id.clone(),
            file_scope_revision: rev,
            consent_source,
        }),
        issued_at_unix_ms: call.now_unix_ms,
        expires_at_unix_ms: call
            .now_unix_ms
            .saturating_add(DIRECTORY_SCOPE_GRANT_TTL_MS),
        remaining_uses: 1,
        limits,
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

/// Verifies at outbox claim time that the conversation directory referenced by
/// a `DirectoryScope` grant is still live and approved.
pub(super) fn verify_session_on(
    session: &PersistedAgentSession,
    grant: &CapabilityGrant,
    now_unix_ms: u64,
) -> Result<(), DbErr> {
    let desk_agent_protocol::capability_grant::CapabilityGrantIssuer::DirectoryScope(provenance) =
        &grant.issued_by
    else {
        return Err(invalid());
    };
    if !desk_diagnose_core::file_model_input::is_directory_tree_read(&grant.tool_name) {
        return Err(invalid());
    }
    let subject = session
        .file_scope_subject(
            &session.actor_id,
            &grant.target_device_id,
            &session.conversation_id,
        )
        .map_err(|_| invalid())?;
    let (rev, consent_source, _) = session
        .file_scope
        .live_approved_directory_authority(
            &subject,
            provenance.file_scope_revision,
            &provenance.directory_request_id,
            now_unix_ms,
        )
        .map_err(|_| invalid())?;
    if consent_source != provenance.consent_source || rev < provenance.file_scope_revision {
        return Err(invalid());
    }
    Ok(())
}
