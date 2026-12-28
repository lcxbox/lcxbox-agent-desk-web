//! Independent review of each concrete UI call under an AI-approved scope.
//! The prepared capability work remains the sole dispatch authority.

use crate::capability_grant_store::{
    CAPABILITY_WORK_KIND, CAPABILITY_WORK_PREPARED, GRANT_STATUS_ACTIVE, decode_grant,
    decode_prepared_payload,
};
use crate::config::connection::{DatabaseConnection, DatabaseTransaction};
use crate::entity::{
    agent_action_item, agent_approval_delegation as delegation_row,
    agent_approval_review as review_row, agent_capability_grant, agent_goal_run, agent_session,
};
use desk_agent_protocol::capability_grant::CapabilityGrantIssuer;
use desk_agent_protocol::capability_provider::ProductSurface;
use desk_diagnose_core::approval_egress::{
    AuthorizedApprovalReview, SourceReviewBinding, authorize_source_review_egress,
};
use desk_diagnose_core::approval_review::{
    APPROVAL_REVIEW_LEASE_MS, APPROVAL_REVIEW_SOURCE_CONCRETE_CALL,
    APPROVAL_REVIEW_STATUS_APPROVED, APPROVAL_REVIEW_STATUS_DENIED, APPROVAL_REVIEW_STATUS_EXPIRED,
    APPROVAL_REVIEW_STATUS_REVIEWING, APPROVAL_REVIEW_STATUS_UNAVAILABLE, ApprovalAuthorityFact,
    ApprovalAuthorityStatus, ApprovalInputKind, ApprovalReviewCandidate, ApprovalReviewDecision,
    ApprovalSource, ApprovalVerdict, SourceReviewInput, candidate_sha256,
    concrete_call_review_identity, prepare_source_review,
};
use desk_diagnose_core::chat::ToolCall;
use desk_diagnose_core::provider_registry::ProviderRegistry;
use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ColumnTrait, DbErr, EntityTrait, QueryFilter, Set};
use sha2::{Digest, Sha256};
use std::{future::Future, pin::Pin};

use crate::agent_approval_store::ClaimedPermissionReview;

#[derive(Debug, Clone)]
pub enum ConcreteReviewResult {
    Limited,
    NotRequired,
    Approved,
    /// The reviewer's reason with what it saw, for provenance checks.
    Denied(Box<desk_diagnose_core::proposal_review::provenance::AiDecisionReason>),
    Unavailable,
}

struct PreparedReview {
    denial_keys: desk_diagnose_core::approval_review::denial::DenialKeys,
    existing: Option<Box<review_row::Model>>,
    candidate: ApprovalReviewCandidate,
    authorized: Option<AuthorizedApprovalReview>,
    destination: desk_agent_protocol::data_lineage::DestinationIdentity,
    model_config_revision: u64,
    max_context_tokens: u64,
    runtime_max_output_tokens: u64,
}

#[allow(clippy::large_enum_variant)]
enum ClaimState {
    NotRequired,
    Existing(ConcreteReviewResult),
    Claimed(ApprovalReviewCandidate, ClaimedPermissionReview),
}

pub struct ConcreteSubject<'a> {
    pub work_id: i64,
    pub server_call_id: &'a str,
    pub turn_id: &'a str,
    pub conversation_id: &'a str,
    pub actor_id: &'a str,
    pub device_id: &'a str,
    pub canonical_input_json: &'a str,
    pub call: &'a ToolCall,
}

fn invalid() -> DbErr {
    DbErr::Custom("concrete UI review is stale or inconsistent".into())
}

fn as_i64(value: u64) -> Result<i64, DbErr> {
    value.try_into().map_err(|_| invalid())
}

// Keep reviewer child states out of the UI dispatcher's poll frame. Boxing in
// a separate constructor also avoids its temporary state copies in that caller.
#[inline(never)]
fn prepare_on<'a>(
    txn: &'a DatabaseTransaction,
    subject: &'a ConcreteSubject<'a>,
    registry: &'a ProviderRegistry,
    expires_at: Option<u64>,
    frozen: Option<&'a ApprovalReviewCandidate>,
    now_unix_ms: u64,
) -> Pin<Box<impl Future<Output = Result<Option<PreparedReview>, DbErr>> + 'a>> {
    Box::pin(prepare_on_inner(
        txn,
        subject,
        registry,
        expires_at,
        frozen,
        now_unix_ms,
    ))
}

async fn prepare_on_inner(
    txn: &DatabaseTransaction,
    subject: &ConcreteSubject<'_>,
    registry: &ProviderRegistry,
    expires_at: Option<u64>,
    frozen: Option<&ApprovalReviewCandidate>,
    now_unix_ms: u64,
) -> Result<Option<PreparedReview>, DbErr> {
    let row = desk_diagnose_core::future::boxed(|| async {
        agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(subject.conversation_id))
            .filter(agent_session::Column::ActorId.eq(subject.actor_id))
            .filter(agent_session::Column::DeviceId.is_in(["", subject.device_id]))
            .one(txn)
            .await
    })
    .await?
    .ok_or_else(invalid)?;
    let mut session = PersistedAgentSession::decode_json(&row.state_json).map_err(|_| invalid())?;
    session.version = row.version;
    if session.device_id != row.device_id
        || session.surface != AgentSessionSurface::AiAgent
        || !session.turn_state.is_active()
        || !session.allows_delegated_review()
        || session.current_turn_id.as_deref() != Some(subject.turn_id)
        || session.conversation_id != subject.conversation_id
        || session.actor_id != subject.actor_id
        || (if session.device_id.is_empty() {
            !session.admits_agent_device(subject.device_id)
        } else {
            session.device_id != subject.device_id
        })
    {
        return Err(invalid());
    }
    let work = desk_diagnose_core::future::boxed(|| async {
        agent_action_item::Entity::find_by_id(subject.work_id)
            .one(txn)
            .await
    })
    .await?
    .ok_or_else(invalid)?;
    if work.kind != CAPABILITY_WORK_KIND
        || work.status != CAPABILITY_WORK_PREPARED
        || work.action_request_id != subject.server_call_id
        || work.turn_id != subject.turn_id
        || work.tool_call_id != subject.server_call_id
        || work.conversation_id != subject.conversation_id
        || work.actor_id != subject.actor_id
        || work.target_device_id != subject.device_id
        || work.policy_revision != session.policy_revision
    {
        return Err(invalid());
    }
    let prepared = decode_prepared_payload(&work)?;
    if prepared.call_id != subject.server_call_id
        || prepared.canonical_input_json != subject.canonical_input_json
        || prepared.tool_name != subject.call.name
        || work.draft_hash != prepared.canonical_input_digest_sha256
        || prepared.canonical_input_digest_sha256
            != format!(
                "{:x}",
                Sha256::digest(prepared.canonical_input_json.as_bytes())
            )
        || prepared.input_revision != session.input_revision
        || prepared.input_watermark != session.latest_input_seq
    {
        return Err(invalid());
    }
    let grant_row = desk_diagnose_core::future::boxed(|| async {
        agent_capability_grant::Entity::find()
            .filter(
                agent_capability_grant::Column::GrantId
                    .eq(prepared.source.grant_id().ok_or_else(invalid)?),
            )
            .one(txn)
            .await
    })
    .await?
    .ok_or_else(invalid)?;
    if grant_row.status != GRANT_STATUS_ACTIVE {
        return Err(invalid());
    }
    let grant = decode_grant(&grant_row)?;
    if grant.run_id != subject.conversation_id
        || grant.actor_id != subject.actor_id
        || grant.target_device_id != subject.device_id
        || grant.tool_name != subject.call.name
        || grant.provider_id != prepared.provider_id
        || grant.capability_id != prepared.capability_id
    {
        return Err(invalid());
    }
    let CapabilityGrantIssuer::AiApproval(parent) = &grant.issued_by else {
        return Ok(None);
    };
    let Some(expected) =
        concrete_call_review_identity(&grant, subject.server_call_id, subject.canonical_input_json)
            .map_err(|_| invalid())?
    else {
        return Ok(None);
    };
    desk_diagnose_core::future::boxed(|| async {
        crate::agent_approval_store::current_grant_parent_on(txn, &session, &grant, now_unix_ms)
            .await
    })
    .await?;
    let stored = desk_diagnose_core::future::boxed(|| async {
        delegation_row::Entity::find()
            .filter(delegation_row::Column::DelegationId.eq(&parent.delegation_id))
            .filter(delegation_row::Column::ActorId.eq(subject.actor_id))
            .one(txn)
            .await
    })
    .await?
    .ok_or_else(invalid)?;
    let delegation = crate::agent_approval_store::decode(&stored)?;
    let config = desk_diagnose_core::future::boxed(|| async {
        crate::approval_model_provider::load(txn).await
    })
    .await?;
    if config.unavailable_reason().is_some() {
        return Err(invalid());
    }
    let model_config_revision =
        u64::try_from(config.configuration_revision).map_err(|_| invalid())?;
    let destination = config.destination_identity().map_err(|_| invalid())?;
    let goal_row = desk_diagnose_core::future::boxed(|| async {
        agent_goal_run::Entity::find()
            .filter(agent_goal_run::Column::ConversationId.eq(subject.conversation_id))
            .filter(agent_goal_run::Column::ActorId.eq(subject.actor_id))
            .filter(agent_goal_run::Column::DeviceId.eq(&session.device_id))
            .filter(agent_goal_run::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
            .one(txn)
            .await
    })
    .await?;
    let goal = goal_row
        .as_ref()
        .map(crate::agent_goal_store::decode)
        .transpose()?;
    let capability = registry
        .capability_for_tool(&subject.call.name)
        .ok_or_else(invalid)?;
    let provider = registry
        .provider_for_capability(&capability.wire.capability_id)
        .ok_or_else(invalid)?;
    if provider.wire.provider_id != grant.provider_id
        || capability.wire.input_schema_version != grant.tool_schema_version
        || capability.wire.effect != grant.effect
        || !capability
            .wire
            .surfaces
            .contains(&ProductSurface::OssPersonalOwner)
    {
        return Err(invalid());
    }
    let risk =
        desk_diagnose_core::provider_preflight::classify_provider_call(capability, subject.call)
            .map_err(|_| invalid())?;
    if risk > grant.risk_tier {
        return Err(invalid());
    }
    let descriptor_json = serde_json::json!({
        "provider_id": &provider.wire.provider_id,
        "tool_name": &subject.call.name,
        "provider": &provider.wire,
        "capability": &capability.wire,
        "tool_spec": &capability.tool_spec,
        "risk_tier": risk,
    })
    .to_string();
    let existing = if frozen.is_none() {
        desk_diagnose_core::future::boxed(|| async {
            review_row::Entity::find()
                .filter(review_row::Column::CandidateId.eq(&expected.candidate_id))
                .one(txn)
                .await
        })
        .await?
        .map(Box::new)
    } else {
        None
    };
    let binding = existing
        .as_ref()
        .map(|row| {
            let authority: desk_diagnose_core::subagent::reservation::ReviewCallAuthority =
                serde_json::from_str(row.call_authority_json.as_deref().ok_or_else(invalid)?)
                    .map_err(|_| invalid())?;
            if authority.candidate_id != expected.candidate_id {
                return Err(invalid());
            }
            Ok(authority.context_binding)
        })
        .transpose()?;
    let expiry = match &existing {
        Some(row) => u64::try_from(row.expires_at).map_err(|_| invalid())?,
        None => expires_at.unwrap_or_else(|| now_unix_ms.saturating_add(5 * 60 * 1_000)),
    };
    if expiry <= now_unix_ms {
        return Err(invalid());
    }
    let source = ApprovalSource::ConcreteCall {
        call_id: subject.server_call_id.to_owned(),
        grant_id: grant.grant_id.clone(),
    };
    let mut candidate = if let Some(frozen) = frozen {
        frozen.clone()
    } else {
        prepare_source_review(
            SourceReviewInput {
                session: &session,
                delegation: &delegation,
                goal: goal.as_ref(),
                source: source.clone(),
                tool_name: &subject.call.name,
                descriptor_json: &descriptor_json,
                risk,
                input_kind: ApprovalInputKind::ConcreteCall,
                action_json: &prepared.canonical_input_json,
                expires_at_unix_ms: expiry,
                current_authority: vec![ApprovalAuthorityFact {
                    source: source.clone(),
                    status: ApprovalAuthorityStatus::ActiveGrant,
                    decision_event_id: Some(parent.decision_event_id.clone()),
                    active_grant_ids: vec![grant.grant_id.clone()],
                    dispatch_ids: vec![],
                }],
                now_unix_ms,
                skill_base: None,
            },
            subject.device_id,
            binding.as_ref(),
            Some(&subject.call.id),
        )
        .map_err(|_| invalid())?
    };
    if candidate.candidate_id != expected.candidate_id
        || candidate.action_sha256 != expected.action_sha256
    {
        return Err(invalid());
    }
    if frozen.is_none() && existing.is_none() {
        // A call using owner secrets quotes the records that entered them; it
        // is never reviewed without them.
        let refs = desk_diagnose_core::approval_review::action_secret_refs(&candidate);
        if !refs.is_empty() {
            let refs: Vec<&str> = refs.iter().map(String::as_str).collect();
            let records = desk_diagnose_core::future::boxed(|| {
                crate::agent_secrets::source_records_on(txn, &session, &refs)
            })
            .await?
            .ok_or_else(invalid)?;
            desk_diagnose_core::approval_review::attach_secret_sources(&mut candidate, &records)
                .map_err(|_| invalid())?;
        }
        desk_diagnose_core::approval_review::fit_review_context(
            &mut candidate,
            &session,
            usize::try_from(config.gateway.max_context_tokens.ok_or_else(invalid)?)
                .map_err(|_| invalid())?,
        )
        .map_err(|_| invalid())?;
    }
    let authorized = if frozen.is_some() || existing.is_some() {
        desk_diagnose_core::approval_egress::validate_source_review_current(
            &candidate,
            &SourceReviewBinding {
                device_id: subject.device_id,
                source: &source,
                tool_call_id: &subject.call.id,
                turn_id: subject.turn_id,
                lease_token: session.lease_token,
                tool_name: &subject.call.name,
                action_json: &prepared.canonical_input_json,
                descriptor_json: &descriptor_json,
                risk,
                input_kind: ApprovalInputKind::ConcreteCall,
                input_revision: session.input_revision,
                expires_at_unix_ms: expiry,
            },
            &session,
            goal.as_ref(),
            &delegation,
            now_unix_ms,
        )
        .map_err(|_| invalid())?;
        None
    } else {
        let records = crate::agent_approval_store::secret_records_on(txn, &session, &candidate)
            .await
            .map_err(|_| invalid())?;
        let known_secrets = desk_diagnose_core::future::boxed(|| {
            crate::agent_secrets::known_for(
                txn,
                &session.actor_id,
                session.agent_role.secret_scope(&session.conversation_id).0,
            )
        })
        .await
        .map_err(|_| invalid())?;
        Some(
            authorize_source_review_egress(
                &candidate,
                &SourceReviewBinding {
                    device_id: subject.device_id,
                    source: &source,
                    tool_call_id: &subject.call.id,
                    turn_id: subject.turn_id,
                    lease_token: session.lease_token,
                    tool_name: &subject.call.name,
                    action_json: &prepared.canonical_input_json,
                    descriptor_json: &descriptor_json,
                    risk,
                    input_kind: ApprovalInputKind::ConcreteCall,
                    input_revision: session.input_revision,
                    expires_at_unix_ms: expiry,
                },
                &session,
                goal.as_ref(),
                &delegation,
                &destination,
                now_unix_ms,
                &records,
            )
            .map(|mut authorized| {
                authorized.known_secrets = known_secrets;
                authorized
            })
            .map_err(|_| invalid())?,
        )
    };
    Ok(Some(PreparedReview {
        denial_keys: desk_diagnose_core::approval_review::denial::DenialKeys::for_candidate(
            &session, &candidate,
        ),
        existing,
        candidate,
        authorized,
        destination,
        model_config_revision,
        max_context_tokens: u64::try_from(config.gateway.max_context_tokens.ok_or_else(invalid)?)
            .map_err(|_| invalid())?,
        runtime_max_output_tokens: u64::try_from(config.gateway.runtime_max_output_tokens)
            .map_err(|_| invalid())?,
    }))
}

#[inline(never)]
fn claim<'a>(
    db: &'a DatabaseConnection,
    subject: &'a ConcreteSubject<'a>,
    registry: &'a ProviderRegistry,
    now_unix_ms: u64,
) -> Pin<Box<impl Future<Output = Result<ClaimState, DbErr>> + 'a>> {
    Box::pin(claim_inner(db, subject, registry, now_unix_ms))
}

async fn claim_inner(
    db: &DatabaseConnection,
    subject: &ConcreteSubject<'_>,
    registry: &ProviderRegistry,
    now_unix_ms: u64,
) -> Result<ClaimState, DbErr> {
    let txn = desk_diagnose_core::future::boxed(|| async {
        crate::db::begin_write(db, delegation_row::Entity).await
    })
    .await?;
    let Some(mut initial) = desk_diagnose_core::future::boxed(|| async {
        prepare_on(&txn, subject, registry, None, None, now_unix_ms).await
    })
    .await?
    else {
        return Ok(ClaimState::NotRequired);
    };
    let existing = initial.existing.take();
    let prepared = if let Some(row) = &existing {
        prepare_on(
            &txn,
            subject,
            registry,
            Some(u64::try_from(row.expires_at).map_err(|_| invalid())?),
            Some(&initial.candidate),
            now_unix_ms,
        )
        .await?
        .ok_or_else(invalid)?
    } else {
        initial
    };
    let candidate = &prepared.candidate;
    let candidate_digest = candidate_sha256(candidate).map_err(|_| invalid())?;
    if let Some(row) = existing {
        if row.conversation_id != candidate.conversation_id
            || row.actor_id != candidate.owner_id
            || row.device_id != candidate.device_id
            || row.delegation_id != candidate.delegation_id
            || row.source_kind != APPROVAL_REVIEW_SOURCE_CONCRETE_CALL
            || row.source_id != subject.server_call_id
            || row.action_sha256 != candidate.action_sha256
            || row.candidate_sha256 != candidate_digest
            || row.expires_at != as_i64(candidate.expires_at_unix_ms)?
        {
            return Err(invalid());
        }
        let result = match row.status.as_str() {
            APPROVAL_REVIEW_STATUS_APPROVED => {
                let decision: ApprovalReviewDecision =
                    serde_json::from_str(row.decision_json.as_deref().ok_or_else(invalid)?)
                        .map_err(|_| invalid())?;
                decision.validate_for(candidate).map_err(|_| invalid())?;
                if decision.verdict != ApprovalVerdict::Approve {
                    return Err(invalid());
                }
                ConcreteReviewResult::Approved
            }
            APPROVAL_REVIEW_STATUS_DENIED => {
                let decision: ApprovalReviewDecision =
                    serde_json::from_str(row.decision_json.as_deref().ok_or_else(invalid)?)
                        .map_err(|_| invalid())?;
                decision.validate_for(candidate).map_err(|_| invalid())?;
                if decision.verdict != ApprovalVerdict::Deny {
                    return Err(invalid());
                }
                ConcreteReviewResult::Denied(Box::new(
                    desk_diagnose_core::proposal_review::provenance::AiDecisionReason::from_review(
                        &decision, candidate,
                    ),
                ))
            }
            _ => ConcreteReviewResult::Unavailable,
        };
        desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
        crate::approval_metrics::committed(db, &prepared.candidate.candidate_id);
        return Ok(ClaimState::Existing(result));
    }
    if desk_diagnose_core::future::send_phase(|| {
        super::agent_approval_store::review_limit_reached(&txn, &prepared.denial_keys)
    })
    .await?
    {
        return Ok(ClaimState::Existing(ConcreteReviewResult::Limited));
    }
    let stored = desk_diagnose_core::future::boxed(|| async {
        delegation_row::Entity::find()
            .filter(delegation_row::Column::DelegationId.eq(&candidate.delegation_id))
            .filter(delegation_row::Column::ActorId.eq(&candidate.owner_id))
            .one(&txn)
            .await
    })
    .await?
    .ok_or_else(invalid)?;
    let mut delegation = crate::agent_approval_store::decode(&stored)?;
    let authorized = prepared.authorized.as_ref().ok_or_else(invalid)?;
    let reserved_tokens = desk_diagnose_core::approval_usage::reviewer_token_reservation(
        &authorized
            .model_request_for_attempt(candidate, &Default::default())
            .map_err(|_| invalid())?,
        prepared.max_context_tokens,
        prepared.runtime_max_output_tokens,
    )
    .ok_or_else(invalid)?;
    delegation
        .reserve_tokens(reserved_tokens)
        .map_err(|_| invalid())?;
    let changed = delegation_row::Entity::update_many()
        .col_expr(
            delegation_row::Column::StateJson,
            Expr::value(serde_json::to_string(&delegation).map_err(|_| invalid())?),
        )
        .col_expr(
            delegation_row::Column::Version,
            Expr::value(as_i64(delegation.ledger_version)?),
        )
        .col_expr(
            delegation_row::Column::UpdatedAt,
            Expr::value(as_i64(now_unix_ms)?),
        )
        .filter(delegation_row::Column::Id.eq(stored.id))
        .filter(delegation_row::Column::Version.eq(stored.version))
        .filter(delegation_row::Column::Status.eq("active"))
        .exec(&txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    let lease_owner = format!("oss-ui-review-{}", uuid::Uuid::new_v4());
    let lease_deadline_unix_ms = now_unix_ms
        .saturating_add(APPROVAL_REVIEW_LEASE_MS)
        .min(candidate.expires_at_unix_ms);
    review_row::ActiveModel {
        candidate_id: Set(candidate.candidate_id.clone()),
        conversation_id: Set(candidate.conversation_id.clone()),
        actor_id: Set(candidate.owner_id.clone()),
        device_id: Set(candidate.device_id.clone()),
        delegation_id: Set(candidate.delegation_id.clone()),
        model_config_revision: Set(as_i64(prepared.model_config_revision)?),
        source_kind: Set(APPROVAL_REVIEW_SOURCE_CONCRETE_CALL.into()),
        source_id: Set(subject.server_call_id.to_owned()),
        denial_key: Set(Some(prepared.denial_keys.reviewed.clone())),
        action_sha256: Set(candidate.action_sha256.clone()),
        candidate_sha256: Set(candidate_digest),
        decision_json: Set(None),
        status: Set(APPROVAL_REVIEW_STATUS_REVIEWING.into()),
        lease_epoch: Set(1),
        lease_owner: Set(Some(lease_owner.clone())),
        lease_deadline: Set(Some(as_i64(lease_deadline_unix_ms)?)),
        reserved_tokens: Set(as_i64(reserved_tokens)?),
        expires_at: Set(as_i64(candidate.expires_at_unix_ms)?),
        created_at: Set(as_i64(now_unix_ms)?),
        updated_at: Set(as_i64(now_unix_ms)?),
        ..Default::default()
    }
    .insert(&txn)
    .await?;
    let (call_authority, delegation_call) = crate::agent_subagent_store::reserve_review_call_on(
        &txn,
        candidate,
        &prepared.destination,
        authorized,
        reserved_tokens,
        prepared.runtime_max_output_tokens,
        i64::try_from(now_unix_ms).map_err(|_| invalid())?,
    )
    .await?;
    desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
    Ok(ClaimState::Claimed(
        prepared.candidate.clone(),
        ClaimedPermissionReview {
            statistics: std::sync::Arc::new(std::sync::Mutex::new(
                desk_diagnose_core::approval_observation::ReviewTracking::new(
                    &call_authority,
                    now_unix_ms as i64,
                ),
            )),
            call_authority,
            delegation_call,
            candidate_id: prepared.candidate.candidate_id,
            lease_epoch: 1,
            lease_owner,
            lease_deadline_unix_ms,
            model_destination: prepared.destination,
            model_config_revision: prepared.model_config_revision,
            authorized: prepared.authorized.ok_or_else(invalid)?,
        },
    ))
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn settle<'a>(
    db: &'a DatabaseConnection,
    subject: &'a ConcreteSubject<'a>,
    registry: &'a ProviderRegistry,
    candidate: &'a ApprovalReviewCandidate,
    claim: &'a ClaimedPermissionReview,
    decision: Option<&'a ApprovalReviewDecision>,
    actual_tokens: Option<u64>,
    now_unix_ms: u64,
) -> Pin<Box<impl Future<Output = Result<ConcreteReviewResult, DbErr>> + 'a>> {
    Box::pin(settle_inner(
        db,
        subject,
        registry,
        candidate,
        claim,
        decision,
        actual_tokens,
        now_unix_ms,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn settle_inner(
    db: &DatabaseConnection,
    subject: &ConcreteSubject<'_>,
    registry: &ProviderRegistry,
    candidate: &ApprovalReviewCandidate,
    claim: &ClaimedPermissionReview,
    decision: Option<&ApprovalReviewDecision>,
    actual_tokens: Option<u64>,
    now_unix_ms: u64,
) -> Result<ConcreteReviewResult, DbErr> {
    let candidate_digest = candidate_sha256(candidate).map_err(|_| invalid())?;
    let txn = desk_diagnose_core::future::boxed(|| async {
        crate::db::begin_write(db, delegation_row::Entity).await
    })
    .await?;
    let row = desk_diagnose_core::future::boxed(|| async {
        review_row::Entity::find()
            .filter(review_row::Column::CandidateId.eq(&candidate.candidate_id))
            .one(&txn)
            .await
    })
    .await?
    .ok_or_else(invalid)?;
    if row.status != APPROVAL_REVIEW_STATUS_REVIEWING
        || row.source_kind != APPROVAL_REVIEW_SOURCE_CONCRETE_CALL
        || row.source_id != subject.server_call_id
        || row.conversation_id != subject.conversation_id
        || row.actor_id != subject.actor_id
        || row.device_id != subject.device_id
        || row.delegation_id != candidate.delegation_id
        || row.action_sha256 != candidate.action_sha256
        || row.candidate_sha256 != candidate_digest
        || row.lease_owner.as_deref() != Some(claim.lease_owner.as_str())
        || row.lease_epoch != as_i64(claim.lease_epoch)?
        || row.reserved_tokens <= 0
    {
        return Err(invalid());
    }
    let stored = desk_diagnose_core::future::boxed(|| async {
        delegation_row::Entity::find()
            .filter(delegation_row::Column::DelegationId.eq(&candidate.delegation_id))
            .filter(delegation_row::Column::ActorId.eq(subject.actor_id))
            .one(&txn)
            .await
    })
    .await?
    .ok_or_else(invalid)?;
    let mut delegation = crate::agent_approval_store::decode(&stored)?;
    let current = desk_diagnose_core::future::boxed(|| async {
        prepare_on(
            &txn,
            subject,
            registry,
            Some(candidate.expires_at_unix_ms),
            Some(candidate),
            now_unix_ms,
        )
        .await
    })
    .await
    .ok()
    .flatten()
    .is_some_and(|prepared| {
        prepared.candidate == *candidate
            && row.model_config_revision == as_i64(prepared.model_config_revision).unwrap_or(-1)
            && prepared.destination == claim.model_destination
    });
    let expired = now_unix_ms >= candidate.expires_at_unix_ms
        || row
            .lease_deadline
            .is_none_or(|deadline| deadline <= as_i64(now_unix_ms).unwrap_or(i64::MAX));
    let physical = crate::agent_subagent_store::settle_review_call_on(
        &txn,
        &row,
        actual_tokens,
        i64::try_from(now_unix_ms).map_err(|_| invalid())?,
    )
    .await?;
    let actual_tokens = physical.tokens;
    let accounted = physical.settlement(row.reserved_tokens)?;
    let usage_in_bounds = actual_tokens.is_none_or(|used| used <= row.reserved_tokens as u64);
    let valid_decision = physical.dispatched
        && decision.is_some_and(|review| review.validate_for(candidate).is_ok());
    let status = if expired {
        APPROVAL_REVIEW_STATUS_EXPIRED
    } else if !current || !usage_in_bounds || !valid_decision {
        APPROVAL_REVIEW_STATUS_UNAVAILABLE
    } else {
        match decision.map(|review| review.verdict) {
            Some(ApprovalVerdict::Approve) => APPROVAL_REVIEW_STATUS_APPROVED,
            Some(ApprovalVerdict::Deny) => APPROVAL_REVIEW_STATUS_DENIED,
            _ => APPROVAL_REVIEW_STATUS_UNAVAILABLE,
        }
    };
    if row.usage_settlement_json.is_none() {
        if physical.dispatched {
            delegation
                .settle_tokens(row.reserved_tokens as u64, Some(accounted.tokens))
                .map_err(|_| invalid())?;
        } else {
            delegation
                .release_unstarted_review_tokens(row.reserved_tokens as u64)
                .map_err(|_| invalid())?;
        }
        crate::agent_approval_usage::record_usage_on(
            &txn,
            &row,
            accounted,
            i64::try_from(now_unix_ms).map_err(|_| invalid())?,
        )
        .await?;
    }
    let changed = delegation_row::Entity::update_many()
        .col_expr(
            delegation_row::Column::StateJson,
            Expr::value(serde_json::to_string(&delegation).map_err(|_| invalid())?),
        )
        .col_expr(
            delegation_row::Column::Version,
            Expr::value(as_i64(delegation.ledger_version)?),
        )
        .col_expr(
            delegation_row::Column::UpdatedAt,
            Expr::value(as_i64(now_unix_ms)?),
        )
        .filter(delegation_row::Column::Id.eq(stored.id))
        .filter(delegation_row::Column::Version.eq(stored.version))
        .exec(&txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    let decision_json = if valid_decision && usage_in_bounds {
        decision
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| invalid())?
    } else {
        None
    };
    let observation_reason = if delegation.status
        != desk_diagnose_core::approval_delegation::ApprovalDelegationStatus::Active
    {
        Some(desk_diagnose_core::approval_observation::ReviewReason::Revoked)
    } else if now_unix_ms >= candidate.expires_at_unix_ms {
        Some(desk_diagnose_core::approval_observation::ReviewReason::CandidateExpired)
    } else if row.lease_deadline.is_some_and(|v| v <= now_unix_ms as i64) {
        Some(desk_diagnose_core::approval_observation::ReviewReason::LeaseExpired)
    } else if !current {
        Some(desk_diagnose_core::approval_observation::ReviewReason::SourceChanged)
    } else if !usage_in_bounds {
        Some(desk_diagnose_core::approval_observation::ReviewReason::Budget)
    } else {
        None
    };
    let statistics_json = crate::approval_metrics::settled_json(
        &row,
        claim.statistics.try_lock().ok().map(|value| value.clone()),
        status,
        observation_reason,
        now_unix_ms as i64,
    );
    let changed = review_row::Entity::update_many()
        .col_expr(
            review_row::Column::StatisticsJson,
            Expr::value(statistics_json),
        )
        .col_expr(review_row::Column::Status, Expr::value(status))
        .col_expr(review_row::Column::DecisionJson, Expr::value(decision_json))
        .col_expr(
            review_row::Column::LeaseOwner,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            review_row::Column::LeaseDeadline,
            Expr::value(Option::<i64>::None),
        )
        .col_expr(
            review_row::Column::UpdatedAt,
            Expr::value(as_i64(now_unix_ms)?),
        )
        .filter(review_row::Column::Id.eq(row.id))
        .filter(review_row::Column::Status.eq(APPROVAL_REVIEW_STATUS_REVIEWING))
        .filter(review_row::Column::LeaseEpoch.eq(row.lease_epoch))
        .filter(review_row::Column::LeaseOwner.eq(&claim.lease_owner))
        .exec(&txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    if row.delegation_reservation_id.is_some() {
        desk_agent_data_store::agent_view_clock::bump_on(&txn, &row.conversation_id).await?;
    }
    desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
    crate::approval_metrics::committed(db, &candidate.candidate_id);
    Ok(match status {
        APPROVAL_REVIEW_STATUS_APPROVED => ConcreteReviewResult::Approved,
        APPROVAL_REVIEW_STATUS_DENIED => ConcreteReviewResult::Denied(Box::new(
            desk_diagnose_core::proposal_review::provenance::AiDecisionReason::from_review(
                decision.ok_or_else(invalid)?,
                candidate,
            ),
        )),
        _ => ConcreteReviewResult::Unavailable,
    })
}

/// A claimed review is dialed once and settled before the source work can
/// record any dispatch intent. Crashes leave the claim for lease expiry, not
/// another model call with the same action identity.
#[inline(never)]
pub fn review_prepared_call<'a>(
    db: &'a DatabaseConnection,
    registry: &'a ProviderRegistry,
    subject: &'a ConcreteSubject<'a>,
) -> Pin<Box<impl Future<Output = Result<ConcreteReviewResult, DbErr>> + 'a>> {
    Box::pin(review_prepared_call_inner(db, registry, subject))
}

async fn review_prepared_call_inner(
    db: &DatabaseConnection,
    registry: &ProviderRegistry,
    subject: &ConcreteSubject<'_>,
) -> Result<ConcreteReviewResult, DbErr> {
    let now_unix_ms =
        u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| invalid())?;
    let (candidate, claim) = match claim(db, subject, registry, now_unix_ms).await? {
        ClaimState::NotRequired => return Ok(ConcreteReviewResult::NotRequired),
        ClaimState::Existing(result) => return Ok(result),
        ClaimState::Claimed(candidate, claim) => (candidate, claim),
    };
    let remaining_ms = candidate
        .expires_at_unix_ms
        .saturating_sub(u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0));
    let review_started = std::time::Instant::now();
    let response = tokio::time::timeout(
        std::time::Duration::from_millis(remaining_ms.saturating_sub(1_000)),
        crate::approval_reviewer::call_claimed_permission_review(db, &candidate, &claim),
    )
    .await;
    let review_ms = u64::try_from(review_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if response.is_err()
        && let Ok(mut tracking) = claim.statistics.try_lock()
    {
        tracking.snapshot.reason =
            Some(desk_diagnose_core::approval_observation::ReviewReason::Timeout);
    }
    let (decision, tokens) = match &response {
        Ok(Ok(response)) => (
            response.decision.as_ref(),
            desk_diagnose_core::approval_review::reviewer_billed_tokens(response.usage),
        ),
        _ => (None, None),
    };
    let result = settle(
        db,
        subject,
        registry,
        &candidate,
        &claim,
        decision,
        tokens,
        u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0),
    )
    .await?;
    if let Some(alias) = desk_diagnose_core::model_observability::ObservationAlias::provider_work(
        &subject.work_id.to_string(),
    ) {
        crate::model_metrics::runtime::submit(
            desk_diagnose_core::model_observability::ObservationEvent::deferred_tool(
                alias,
                desk_diagnose_core::model_observability::ObservationPhase::Stage,
                1,
                desk_diagnose_core::model_observability::tool::now_ms(),
                std::collections::BTreeMap::new(),
                desk_diagnose_core::model_observability::PermissionOutcome::NotReached,
                None,
                desk_diagnose_core::model_observability::InputIssue::None,
            )
            .with_tool_extensions(
                desk_diagnose_core::model_observability::ToolStageTimings {
                    ai_review_ms: Some(review_ms),
                    ..Default::default()
                },
                None,
            ),
        );
    }
    Ok(result)
}
