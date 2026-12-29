//! Single-account scheduled approval projection and paired occurrence claim.
use super::*;
use crate::schedule_store::{
    ClaimedContinuation, ContinuationClaim, ContinuationPermissionClaim, ScheduleStore,
};
use desk_signal_facade::model::{auth_context::AuthKind, signal::RemoteDeskTypeEnum};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

pub struct ClaimedScheduledPermission {
    pub target_connection_id: String,
    pub claimed: ClaimedContinuation,
}

/// Takes both leases; immediately pass the result to `resume_scheduled_turn`.
/// Only the single OSS owner can own a scheduled occurrence.
pub async fn claim_scheduled_permission(
    connections: &SharedConnectionMap,
    db: &DatabaseConnection,
    gate: &crate::ai_agent_gate::AiAgentGate,
    run_id: &str,
    lease_seconds: u32,
) -> Result<ClaimedScheduledPermission, AgentError> {
    let invalid = || transport_error("scheduled approval is unavailable or no longer current");
    if !gate.is_enabled() {
        return Err(invalid());
    }
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let work = crate::entity::agent_schedule_run::Entity::find()
        .filter(crate::entity::agent_schedule_run::Column::RunId.eq(run_id))
        .filter(crate::entity::agent_schedule_run::Column::OwnerUserId.eq(owner))
        .one(db)
        .await
        .map_err(|_| invalid())?
        .ok_or_else(invalid)?;
    if work.status != "awaiting_permission"
        || work.cancel_requested_at.is_some()
        || work.failure_accounted
    {
        return Err(invalid());
    }
    let request = work
        .result_ref
        .as_deref()
        .and_then(|value| value.strip_prefix("permission:"))
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid)?;
    let row = crate::entity::agent_session::Entity::find()
        .filter(crate::entity::agent_session::Column::ConversationId.eq(&work.conversation_id))
        .filter(crate::entity::agent_session::Column::ActorId.eq(owner.to_string()))
        .one(db)
        .await
        .map_err(|_| invalid())?
        .ok_or_else(invalid)?;
    let (session, grants) = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .pending_scheduled_permission(&work.conversation_id, request, &row.device_id)
        .await?
        .ok_or_else(invalid)?;
    let target_device_id = session
        .scheduled_request
        .as_ref()
        .map_or(session.device_id.as_str(), |binding| {
            binding.execution_target.device_id.as_str()
        });
    let target_connection_id = {
        let map = connections.read().await;
        let mut targets = map.values().filter(|target| {
            target.auth_context.auth_kind == AuthKind::TokenAuth
                && target.auth_context.remote_desk_type == RemoteDeskTypeEnum::Server
                && target.client_id.as_deref() == Some(target_device_id)
        });
        let target = targets.next().ok_or_else(invalid)?;
        if targets.next().is_some() {
            return Err(invalid());
        }
        target.model.connection_id.clone()
    };
    let config = crate::model_provider::load(db)
        .await
        .map_err(|_| invalid())?;
    let (providers, inventory, now, readiness) = current_capability_projection(
        db,
        connections,
        Some(&target_connection_id),
        ModelCapabilities {
            image_input: config.supports_image_input,
        },
    )
    .await;
    let readiness = readiness.ok_or_else(invalid)?;
    let exact = desk_diagnose_core::permission_tools::active_exact_authorized_tool_names(
        &grants,
        &session.permission_requests,
        now,
        session.input_revision,
        readiness.revision,
    );
    let mut scope = session.scope_snapshot.clone();
    let needs_ai_parent_check = grants.iter().any(|grant| {
        matches!(
            grant.issued_by,
            desk_agent_protocol::capability_grant::CapabilityGrantIssuer::AiApproval(_)
                | desk_agent_protocol::capability_grant::CapabilityGrantIssuer::ScheduledRunException(_)
        ) && grant.issued_by.ai_approval().is_some()
    });
    let ai_txn = if needs_ai_parent_check {
        Some(
            sea_orm::TransactionTrait::begin(db)
                .await
                .map_err(|_| invalid())?,
        )
    } else {
        None
    };
    for grant in &grants {
        let Some(capability) = providers.capability_for_tool(&grant.tool_name) else {
            continue;
        };
        let Some(provider) = providers.provider_for_capability(&capability.wire.capability_id)
        else {
            continue;
        };
        let issuer_ok = match &grant.issued_by {
            desk_agent_protocol::capability_grant::CapabilityGrantIssuer::UserDecision => true,
            desk_agent_protocol::capability_grant::CapabilityGrantIssuer::AiApproval(_) => {
                match ai_txn.as_ref() {
                    Some(txn) => {
                        crate::agent_approval_store::current_grant_parent_with_deadline_on(
                            txn, &session, grant, now,
                        )
                        .await
                        .is_ok()
                    }
                    None => false,
                }
            }
            desk_agent_protocol::capability_grant::CapabilityGrantIssuer::ScheduledRun {
                ..
            } => false,
            desk_agent_protocol::capability_grant::CapabilityGrantIssuer::ScheduledRunException(
                exc,
            ) => {
                exc.valid_until_unix_ms > now
                    && if grant.issued_by.ai_approval().is_some() {
                        match ai_txn.as_ref() {
                            Some(txn) => {
                                crate::agent_approval_store::current_grant_parent_with_deadline_on(
                                    txn, &session, grant, now,
                                )
                                .await
                                .is_ok()
                            }
                            None => false,
                        }
                    } else {
                        true
                    }
            }
            _ => false,
        };
        if grant.validate().is_err()
            || !issuer_ok
            || grant.surface
                != desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner
            || grant.actor_id != session.actor_id
            || grant.run_id != session.conversation_id
            || grant.target_device_id != target_device_id
            || grant.policy_revision != session.policy_revision
            || grant.readiness_revision != readiness.revision
            || grant.revoked_at_unix_ms.is_some()
            || grant.issued_at_unix_ms > now
            || grant.remaining_uses == 0
            || grant.provider_id != provider.wire.provider_id
            || grant.capability_id != capability.wire.capability_id
            || grant.effect != capability.wire.effect
            || grant.tool_schema_version != capability.wire.input_schema_version
            || !inventory
                .iter()
                .any(|item| item.tool_name == grant.tool_name && item.callable())
        {
            continue;
        }
        let scoped = grant.canonical_input_digest_sha256.is_none()
            && (providers.registered_tools().iter().any(|tool| {
                tool.name() == grant.tool_name
                    && tool.effect == desk_diagnose_core::registry::ToolEffect::ReadOnly
            }) || matches!(
                grant.tool_name.as_str(),
                desk_agent_protocol::tool_names::DIRECTORY_CREATE
                    | desk_diagnose_core::tool_names::FILE_CREATE_TEXT
                    | "spreadsheet_create_file"
                    | "document_create_report"
                    | "draft_create_local"
            ));
        if (scoped || exact.contains(&grant.tool_name))
            && !scope.granted.contains(&capability.required_capability)
        {
            scope.granted.push(capability.required_capability);
        }
    }
    config.apply_command_switch(&mut scope.granted);
    let claimed = ScheduleStore::new(db.clone())
        .claim_continuation_permission(ContinuationPermissionClaim {
            continuation: ContinuationClaim {
                owner,
                run_id,
                node_id: "oss-scheduler",
                lease_seconds,
                policy_revision: session.policy_revision,
                scope,
            },
            request_id: request,
            expected_session_version: session.version,
            expected_run_epoch: work.lease_epoch,
            grants: &grants,
        })
        .await
        .map_err(|_| invalid())?;
    Ok(ClaimedScheduledPermission {
        target_connection_id,
        claimed,
    })
}
