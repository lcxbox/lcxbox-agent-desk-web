//! Per-request authority projection. This is discovery, never dispatch authority.

use std::collections::BTreeSet;

use crate::{provider_registry::ProviderRegistry, session::PersistedAgentSession};

use desk_agent_protocol::{capability_grant::CapabilityGrant, capability_provider::ProductSurface};

pub fn check_file_scope(
    expected: &PersistedAgentSession,
    current: &PersistedAgentSession,
) -> Result<(), desk_agent_protocol::AgentError> {
    if current.input_revision == expected.input_revision
        && current.file_scope.revision() != expected.file_scope.revision()
    {
        return Err(desk_agent_protocol::AgentError{
            kind:desk_agent_protocol::AgentErrorKind::PermissionDenied,
            message:"Conversation directories changed while preparing model context. Retry with current permissions.".into(),
            retryable:true,safe_for_model:true,error_code:None
        });
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
pub struct GrantDisclosureSnapshot {
    pub grants: Vec<CapabilityGrant>,
    pub surface: ProductSurface,
    pub readiness_revision: u64,
    pub ready_capabilities: Vec<desk_agent_protocol::Capability>,
    /// Existing runtime-specific read policy, still checked against real input.
    pub policy_read_capabilities: Vec<desk_agent_protocol::Capability>,
    /// Counted text grants with a recorded use
    /// supporting same-source free reuse (and revocation must trigger rebuild).
    pub reusable_read_grant_ids: BTreeSet<String>,
}

impl GrantDisclosureSnapshot {
    pub fn narrow_inventory(
        &self,
        registry: &ProviderRegistry,
        inventory: &mut [crate::capability_availability::CapabilityAvailability],
    ) {
        for item in inventory {
            if item.callable()
                && registry
                    .capability_for_tool(&item.tool_name)
                    .is_some_and(|capability| {
                        capability.wire.execution_locality
                            != desk_agent_protocol::capability_provider::ExecutionLocality::Central
                            && !self
                                .ready_capabilities
                                .contains(&capability.required_capability)
                    })
            {
                item.ready = false;
                item.reason = Some(if self.readiness_revision == 0 {
                    desk_agent_protocol::capability_provider::CapabilityBlockedReason::EdgeDisconnected
                } else {
                    desk_agent_protocol::capability_provider::CapabilityBlockedReason::AdapterUnavailable
                });
            }
        }
    }
    /// Keep independent scopes intact; never sum balances or union operations.
    pub fn subject_grants(
        &self,
        session: &PersistedAgentSession,
        registry: &ProviderRegistry,
    ) -> Vec<CapabilityGrant> {
        self.grants
            .iter()
            .filter(|grant| {
                grant.validate().is_ok()
                    && grant.actor_id == session.actor_id
                    && grant.run_id == session.conversation_id
                    && grant.target_device_id == session.device_id
                    && grant.surface == self.surface
                    && grant.policy_revision == session.policy_revision
                    && registry
                        .capability_for_tool(&grant.tool_name)
                        .is_some_and(|capability| {
                            capability.wire.capability_id == grant.capability_id
                                && capability.wire.effect == grant.effect
                                && capability.wire.input_schema_version == grant.tool_schema_version
                                && registry
                                    .provider_for_capability(&grant.capability_id)
                                    .is_some_and(|provider| {
                                        provider.wire.provider_id == grant.provider_id
                                    })
                        })
            })
            .cloned()
            .collect()
    }
}

/// Whether a grant is effectively usable for disclosure at `(now, revision)`.
/// Host builders must already exclude grants whose AI parent approval expired.
#[inline(never)]
pub fn is_grant_effective_for_disclosure(
    grant: &CapabilityGrant,
    now: u64,
    revision: u64,
    reusable_read_grant_ids: &BTreeSet<String>,
) -> bool {
    grant.issued_at_unix_ms <= now
        && grant.revoked_at_unix_ms.is_none()
        && grant.readiness_revision == revision
        && (!grant.use_policy.consumes_uses()
            || grant.remaining_uses > 0
            || reusable_read_grant_ids.contains(&grant.grant_id))
}

/// Compare two disclosure snapshots using only effectively usable grants so
/// exhausted/revoked historical rows never force spurious context rebuilds.
#[inline(never)]
pub fn effective_disclosure_changed(
    before: Option<&GrantDisclosureSnapshot>,
    after: Option<&GrantDisclosureSnapshot>,
    session: &PersistedAgentSession,
    registry: &ProviderRegistry,
    before_now: u64,
    after_now: u64,
) -> bool {
    match (before, after) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some(before), Some(after)) => {
            if before.surface != after.surface
                || before.readiness_revision != after.readiness_revision
                || before.ready_capabilities != after.ready_capabilities
                || before.policy_read_capabilities != after.policy_read_capabilities
            {
                return true;
            }
            let before_effective: Vec<CapabilityGrant> = before
                .subject_grants(session, registry)
                .into_iter()
                .filter(|grant| {
                    is_grant_effective_for_disclosure(
                        grant,
                        before_now,
                        before.readiness_revision,
                        &before.reusable_read_grant_ids,
                    )
                })
                .collect();
            let after_effective: Vec<CapabilityGrant> = after
                .subject_grants(session, registry)
                .into_iter()
                .filter(|grant| {
                    is_grant_effective_for_disclosure(
                        grant,
                        after_now,
                        after.readiness_revision,
                        &after.reusable_read_grant_ids,
                    )
                })
                .collect();
            before_effective != after_effective
        }
    }
}

/// Closed status for a tool that has no currently active matching grant.
pub fn inactive_grant_reason(
    grants: &[CapabilityGrant],
    name: &str,
    _now: u64,
    revision: u64,
) -> &'static str {
    let Some(grant) = grants
        .iter()
        .filter(|grant| grant.tool_name == name)
        .max_by_key(|grant| grant.issued_at_unix_ms)
    else {
        return "no_active_matching_grant";
    };
    if grant.revoked_at_unix_ms.is_some() {
        "grant_revoked"
    } else if grant.remaining_uses == 0 {
        "grant_exhausted"
    } else if grant.readiness_revision != revision {
        "grant_stale_readiness"
    } else {
        "no_active_matching_grant"
    }
}

pub fn active_tool_names(
    grants: &[CapabilityGrant],
    session: &PersistedAgentSession,
    now: u64,
    revision: u64,
) -> std::collections::BTreeSet<String> {
    let exact = crate::permission_tools::active_exact_authorized_tool_names(
        grants,
        &session.permission_requests,
        now,
        session.input_revision,
        revision,
    );
    grants
        .iter()
        .filter(|grant| {
            grant.issued_at_unix_ms <= now
                && grant.remaining_uses > 0
                && grant.revoked_at_unix_ms.is_none()
                && grant.readiness_revision == revision
                && (grant.canonical_input_digest_sha256.is_none()
                    || exact.contains(&grant.tool_name))
        })
        .map(|grant| grant.tool_name.clone())
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use desk_agent_protocol::capability_grant::*;
    pub(crate) fn fixture() -> (
        PersistedAgentSession,
        ProviderRegistry,
        GrantDisclosureSnapshot,
    ) {
        fixture_for(crate::tool_names::INSPECT_DESKTOP_SESSION)
    }

    pub(crate) fn fixture_for(
        tool: &str,
    ) -> (
        PersistedAgentSession,
        ProviderRegistry,
        GrantDisclosureSnapshot,
    ) {
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let capability = registry.capability_for_tool(tool).unwrap();
        let scope = desk_agent_protocol::AgentScope {
            granted: vec![capability.required_capability],
            expires_at: None,
            policy_name: None,
        };
        let mut session =
            PersistedAgentSession::new("conv", "actor", "device", 1, scope, "2026-09-03T00:00:00Z");
        session.surface = crate::session::AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        let grant = CapabilityGrant {
            schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
            grant_id: "grant".into(),
            actor_id: session.actor_id.clone(),
            run_id: session.conversation_id.clone(),
            input_revision: 1,
            surface: ProductSurface::OssPersonalOwner,
            target_device_id: session.device_id.clone(),
            target_session_id: None,
            provider_id: registry
                .provider_for_capability(&capability.wire.capability_id)
                .unwrap()
                .wire
                .provider_id
                .clone(),
            capability_id: capability.wire.capability_id.clone(),
            tool_name: tool.into(),
            tool_schema_version: capability.wire.input_schema_version,
            effect: capability.wire.effect,
            risk_tier: CapabilityRiskTier::R1,
            resource_scope: vec!["target:current_device".into()],
            operation_scope: vec!["observe".into()],
            export_destinations: vec![],
            allowed_envelope_ids: vec![],
            use_policy: CapabilityGrantUsePolicy::Reusable,
            canonical_input_digest_sha256: None,
            issued_by: CapabilityGrantIssuer::UserDecision,
            issued_at_unix_ms: 100,
            remaining_uses: 1,
            limits: CapabilityGrantLimits {
                max_bytes_per_call: 1024,
                max_items_per_call: 1,
                max_calls: 1,
            },
            policy_revision: 1,
            readiness_revision: 1,
            revoked_at_unix_ms: None,
            revoked_reason: None,
        };
        grant.validate().unwrap();
        let snapshot = GrantDisclosureSnapshot {
            grants: vec![grant],
            surface: ProductSurface::OssPersonalOwner,
            readiness_revision: 1,
            ready_capabilities: vec![capability.required_capability],
            policy_read_capabilities: vec![],
            reusable_read_grant_ids: BTreeSet::new(),
        };
        (session, registry, snapshot)
    }

    #[test]
    fn authority_boundaries_and_other_grants_keep_scopes_separate() {
        let (mut session, registry, mut snapshot) = fixture();
        assert_eq!(snapshot.subject_grants(&session, &registry).len(), 1);
        assert!(active_tool_names(&snapshot.grants, &session, 99, 1).is_empty());
        for now in [100, 999, 1000, 1001] {
            assert_eq!(
                active_tool_names(&snapshot.grants, &session, now, 1).len(),
                1
            );
        }
        session.input_revision = 2;
        assert_eq!(
            active_tool_names(&snapshot.grants, &session, 500, 1).len(),
            1
        );
        assert!(active_tool_names(&snapshot.grants, &session, 500, 2).is_empty());
        let mut other = snapshot.grants[0].clone();
        other.grant_id = "other".into();
        other.resource_scope = vec!["application:other".into()];
        snapshot.grants[0].remaining_uses = 0;
        assert!(active_tool_names(&snapshot.grants, &session, 500, 1).is_empty());
        snapshot.grants.push(other);
        assert_eq!(
            active_tool_names(&snapshot.grants, &session, 500, 1).len(),
            1
        );
        snapshot.grants[1].revoked_at_unix_ms = Some(200);
        snapshot.grants[1].revoked_reason = Some("owner".into());
        assert!(active_tool_names(&snapshot.grants, &session, 500, 1).is_empty());
    }

    #[test]
    fn foreign_subject_and_schema_never_create_authority() {
        let (session, registry, snapshot) = fixture();
        for field in ["actor", "run", "device", "policy", "schema", "surface"] {
            let mut changed = GrantDisclosureSnapshot {
                grants: snapshot.grants.clone(),
                surface: snapshot.surface,
                readiness_revision: 1,
                ready_capabilities: vec![],
                policy_read_capabilities: vec![],
                reusable_read_grant_ids: BTreeSet::new(),
            };
            let grant = &mut changed.grants[0];
            match field {
                "actor" => grant.actor_id = "other".into(),
                "run" => grant.run_id = "other".into(),
                "device" => grant.target_device_id = "other".into(),
                "policy" => grant.policy_revision = 2,
                "schema" => grant.tool_schema_version += 1,
                _ => grant.surface = ProductSurface::ManagerPersonalOwner,
            }
            assert!(
                changed.subject_grants(&session, &registry).is_empty(),
                "{field}"
            );
        }
    }

    #[test]
    fn effective_disclosure_respects_reusable_read_grants_and_revocation() {
        let (session, registry, mut before) = fixture_for(crate::tool_names::READ_TEXT_FILE);
        let grant = &mut before.grants[0];
        grant.resource_scope = vec!["root:selected".into()];
        grant.operation_scope = vec!["read_file".into()];
        grant.validate().unwrap();
        assert!(crate::capability_grant::shares_read_use(grant));
        grant.remaining_uses = 0;
        let mut after = before.clone();
        // Zero remaining uses without reuse eligibility means inactive on both sides.
        assert!(!effective_disclosure_changed(
            Some(&before),
            Some(&after),
            &session,
            &registry,
            500,
            600,
        ));

        // Grant acquires an unreleased same-source use -> effective change.
        after
            .reusable_read_grant_ids
            .insert(after.grants[0].grant_id.clone());
        assert!(effective_disclosure_changed(
            Some(&before),
            Some(&after),
            &session,
            &registry,
            500,
            600,
        ));

        // While the use is recorded, identical snapshot shows no change.
        let mut still_live = after.clone();
        assert!(!effective_disclosure_changed(
            Some(&after),
            Some(&still_live),
            &session,
            &registry,
            500,
            600,
        ));

        for elapsed in [119_000, 120_000, 121_000, 86_400_000] {
            assert!(!effective_disclosure_changed(
                Some(&after),
                Some(&still_live),
                &session,
                &registry,
                500,
                500 + elapsed
            ));
        }
        assert!(effective_disclosure_changed(
            Some(&after),
            Some(&before),
            &session,
            &registry,
            500,
            121_000
        ));
        // Revoking even with reusable_read_grant_ids set invalidates disclosure.
        still_live.grants[0].revoked_at_unix_ms = Some(100);
        still_live.grants[0].revoked_reason = Some("owner".into());
        assert!(effective_disclosure_changed(
            Some(&after),
            Some(&still_live),
            &session,
            &registry,
            500,
            600,
        ));
    }
}
