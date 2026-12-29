//! OSS owner delegation projection. All writes are subject-scoped SQLite
//! transactions; a saved switch is not a grant and cannot dispatch a tool.

use crate::config::connection::{DatabaseConnection, DatabaseTransaction};
use crate::entity::{
    agent_approval_delegation as delegation_row, agent_approval_review as review_row,
    agent_goal_run as goal_row, agent_run_event, agent_session,
};
mod defaults;
pub(crate) use defaults::{
    discover_default_review_roots, open_default_review_on, reviewer_facts_on,
};
mod preference;
pub(crate) use preference::review_mode_current_on;
pub(crate) use preference::{current_no_review_parent_on, preference_for_session_on};
pub use preference::{load_preference, save_preference};

use desk_agent_protocol::ai_agent::approval_mode::AgentApprovalMode;
use desk_diagnose_core::approval_delegation::{
    APPROVAL_DELEGATION_AUDIT_SCHEMA_VERSION, ApprovalDelegation, ApprovalDelegationAuditEvent,
    ApprovalDelegationAuthority, ApprovalDelegationStatus,
};
use desk_diagnose_core::approval_review::PendingRequestKind;
use desk_diagnose_core::approval_review::{
    APPROVAL_REVIEW_SOURCE_PERMISSION_ITEM, APPROVAL_REVIEW_STATUS_APPROVED, ApprovalAuthorityFact,
    MAX_APPROVAL_REFERENCES, permission_review_candidate_id, permission_review_source_id,
    project_permission_authority,
};
use desk_diagnose_core::dynamic_run::{
    AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEvent, AgentRunEventKind, PermissionDecidedEvent,
    PermissionDecisionSource, PermissionItemDecision,
};
use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, QueryTrait, Set, TransactionTrait,
};

/// A claimed review is the sole permission to make one external reviewer call.
/// The raw candidate is never stored a second time in SQLite.
#[derive(Clone)]
pub struct ClaimedPermissionReview {
    pub statistics:
        std::sync::Arc<std::sync::Mutex<desk_diagnose_core::approval_observation::ReviewTracking>>,
    pub call_authority: desk_diagnose_core::subagent::reservation::ReviewCallAuthority,
    pub delegation_call:
        Option<desk_diagnose_core::subagent::reservation::DelegationCallReservation>,
    pub candidate_id: String,
    pub lease_epoch: u64,
    pub lease_owner: String,
    pub lease_deadline_unix_ms: u64,
    pub model_destination: desk_agent_protocol::data_lineage::DestinationIdentity,
    pub model_config_revision: u64,
    pub authorized: desk_diagnose_core::approval_egress::AuthorizedApprovalReview,
}

#[derive(Debug)]
pub enum ReviewStartError {
    Unavailable(desk_diagnose_core::approval_observation::ReviewReason),
    Backend(DbErr),
}
impl From<DbErr> for ReviewStartError {
    fn from(error: DbErr) -> Self {
        if let DbErr::Custom(message) = &error
            && let Some(reason) =
                desk_diagnose_core::subagent::reservation::CallRejection::from_storage(message)
        {
            return Self::Unavailable(reason.review_reason());
        }
        Self::Backend(error)
    }
}

pub(crate) async fn default_reviewer_available<
    C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
>(
    db: &C,
) -> Result<bool, DbErr> {
    Ok(crate::approval_model_provider::load(db)
        .await?
        .destination_identity()
        .is_ok())
}

pub struct PendingPermissionReview {
    pub conversation_id: String,
    pub owner_id: String,
    pub device_id: String,
    pub target_device_id: String,
    pub request_id: String,
    pub kind: PendingRequestKind,
}

/// Page active delegations rather than scanning unbounded conversation JSON.
/// This only discovers work; preparation and claim repeat all authority checks.
pub async fn pending_permission_reviews(
    db: &DatabaseConnection,
    after_id: i64,
    limit: u64,
    now_unix_ms: u64,
) -> Result<(Vec<PendingPermissionReview>, Option<i64>), DbErr> {
    use desk_diagnose_core::dynamic_run::PermissionRequestState;
    let read_db = db.read();
    let db = &read_db;
    let page_size = limit.clamp(1, 64);
    let rows = delegation_row::Entity::find()
        .filter(delegation_row::Column::Id.gt(after_id))
        .filter(delegation_row::Column::Status.eq("active"))
        .order_by_asc(delegation_row::Column::Id)
        .limit(page_size)
        .all(db)
        .await?;
    let next = (rows.len() == page_size as usize)
        .then(|| rows.last().map(|row| row.id))
        .flatten();
    let mut pending = Vec::new();
    let mut default_available = None;
    for row in rows {
        if decode(&row)?.is_system_default() {
            let available = match default_available {
                Some(value) => value,
                None => *default_available.insert(default_reviewer_available(db).await?),
            };
            if !available {
                continue;
            }
        }
        let owner_id = row.actor_id.clone();
        let child_subquery = crate::entity::agent_subagent::Entity::find()
            .select_only()
            .column(crate::entity::agent_subagent::Column::ChildConversationId)
            .filter(
                crate::entity::agent_subagent::Column::RootConversationId.eq(&row.conversation_id),
            )
            .filter(crate::entity::agent_subagent::Column::ActorId.eq(&owner_id))
            .filter(crate::entity::agent_subagent::Column::DeviceId.eq(&row.device_id))
            .filter(crate::entity::agent_subagent::Column::DeletedAtMs.is_null())
            .into_query();
        let goal_open_ids: Vec<String> = crate::entity::agent_goal_open_request::Entity::find()
            .select_only()
            .column(crate::entity::agent_goal_open_request::Column::ConversationId)
            .filter(crate::entity::agent_goal_open_request::Column::ActorId.eq(&owner_id))
            .filter(crate::entity::agent_goal_open_request::Column::DeviceId.eq(&row.device_id))
            .filter(crate::entity::agent_goal_open_request::Column::Status.eq("pending"))
            .filter(
                crate::entity::agent_goal_open_request::Column::ExpiresAt
                    .gt(i64::try_from(now_unix_ms).unwrap_or(i64::MAX)),
            )
            .filter(
                sea_orm::Condition::any()
                    .add(
                        crate::entity::agent_goal_open_request::Column::ConversationId
                            .eq(&row.conversation_id),
                    )
                    .add(
                        crate::entity::agent_goal_open_request::Column::ConversationId
                            .in_subquery(child_subquery.clone()),
                    ),
            )
            .into_tuple()
            .all(db)
            .await?;
        let mut candidate_cond = sea_orm::Condition::any()
            .add(agent_session::Column::HasDecisionPause.eq(true))
            .add(agent_session::Column::PendingApprovalCount.gt(0));
        if !goal_open_ids.is_empty() {
            candidate_cond =
                candidate_cond.add(agent_session::Column::ConversationId.is_in(goal_open_ids));
        }
        let mut session_rows = agent_session::Entity::find()
            .filter(
                agent_session::Column::ConversationSchemaVersion.eq(i32::from(
                    desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
                )),
            )
            .filter(
                sea_orm::Condition::any()
                    .add(agent_session::Column::ConversationId.eq(&row.conversation_id))
                    .add(agent_session::Column::ConversationId.in_subquery(child_subquery)),
            )
            .filter(agent_session::Column::ActorId.eq(&owner_id))
            .filter(agent_session::Column::DeviceId.eq(&row.device_id))
            .filter(candidate_cond)
            .order_by_asc(agent_session::Column::Id)
            .all(db)
            .await?;
        session_rows.sort_by_key(|session_row| {
            (
                session_row.conversation_id != row.conversation_id,
                session_row.id,
            )
        });
        for session_row in session_rows {
            let Ok(session) = PersistedAgentSession::decode_boxed_json(&session_row.state_json)
            else {
                // Invalid current-format data must not block unrelated conversations.
                log::debug!(
                    "Skipping invalid current-format agent snapshot in batch scan: {}",
                    session_row.id
                );
                continue;
            };
            if session.surface != AgentSessionSurface::AiAgent
                || !session.allows_delegated_review()
                || session.approval_delegation_conversation_id() != row.conversation_id
            {
                continue;
            }
            let now_ms = as_i64(now_unix_ms)?;
            if !desk_diagnose_core::future::send_phase(|| {
                crate::agent_subagent_store::shared_approval_current_on(db, &session, now_ms)
            })
            .await?
            {
                continue;
            }
            for record in session.file_scope.records() {
                if desk_diagnose_core::directory_review::pending(
                    &session,
                    &record.proposal.request_id,
                )
                .is_ok()
                {
                    let delegation = decode(&row)?;
                    let tracking = desk_diagnose_core::approval_observation::ReviewTracking::queued(
                        &owner_id,
                        &row.device_id,
                        &session.conversation_id,
                        &row.conversation_id,
                        &delegation.delegation_id,
                        delegation.revision,
                        "directory_proposal",
                        &record.proposal.request_id,
                        now_unix_ms as i64,
                    );
                    crate::approval_metrics::submit(
                        &tracking,
                        desk_diagnose_core::model_observability::ObservationPhase::Started,
                        0,
                        now_unix_ms as i64,
                    );
                    pending.push(PendingPermissionReview {
                        conversation_id: session.conversation_id.clone(),
                        owner_id: row.actor_id.clone(),
                        device_id: row.device_id.clone(),
                        target_device_id: record.device_id.clone(),
                        request_id: record.proposal.request_id.clone(),
                        kind: PendingRequestKind::Directory,
                    });
                }
            }
            if let Some(reference) = session
                .decision_pause
                .as_ref()
                .and_then(|pause| pause.proposal())
                && let Some(proposal) =
                    crate::schedule_store::review_proposal_on(db, &session, &reference)
                        .await
                        .map_err(schedule_error)?
                && proposal.pending(&session, now_unix_ms).is_ok()
            {
                let delegation = decode(&row)?;
                let tracking = desk_diagnose_core::approval_observation::ReviewTracking::queued(
                    &owner_id,
                    &row.device_id,
                    &session.conversation_id,
                    &row.conversation_id,
                    &delegation.delegation_id,
                    delegation.revision,
                    reference.kind.source_kind(),
                    &reference.id,
                    now_unix_ms as i64,
                );
                crate::approval_metrics::submit(
                    &tracking,
                    desk_diagnose_core::model_observability::ObservationPhase::Started,
                    0,
                    now_unix_ms as i64,
                );
                pending.push(PendingPermissionReview {
                    conversation_id: session.conversation_id.clone(),
                    owner_id: row.actor_id.clone(),
                    device_id: row.device_id.clone(),
                    target_device_id: row.device_id.clone(),
                    request_id: reference.id.clone(),
                    kind: reference.kind.into(),
                });
            }
            if session.turn_state.is_active() {
                continue;
            }
            if session.agent_role.is_main()
                && session_row
                    .lease_deadline
                    .is_none_or(|deadline| deadline.timestamp_millis() <= now_unix_ms as i64)
                && let Some(request) = crate::agent_goal_open_store::pending_for_subject(
                    db,
                    &session.conversation_id,
                    &owner_id,
                    &row.device_id,
                )
                .await?
                && request.input_revision == session.input_revision
                && request.expires_at_unix_ms > now_unix_ms
            {
                let delegation = decode(&row)?;
                let tracking = desk_diagnose_core::approval_observation::ReviewTracking::queued(
                    &owner_id,
                    &row.device_id,
                    &session.conversation_id,
                    &row.conversation_id,
                    &delegation.delegation_id,
                    delegation.revision,
                    "goal_proposal",
                    &request.request_id,
                    now_unix_ms as i64,
                );
                crate::approval_metrics::submit(
                    &tracking,
                    desk_diagnose_core::model_observability::ObservationPhase::Started,
                    0,
                    now_unix_ms as i64,
                );
                pending.push(PendingPermissionReview {
                    conversation_id: session.conversation_id.clone(),
                    owner_id: row.actor_id.clone(),
                    device_id: row.device_id.clone(),
                    target_device_id: row.device_id.clone(),
                    request_id: request.request_id,
                    kind: PendingRequestKind::Goal,
                });
            }
            let handed_off = handed_off_permission_request_ids_on(
                db,
                &session.conversation_id,
                &owner_id,
                &row.device_id,
                &session.permission_requests,
            )
            .await?;
            for request in &session.permission_requests {
                if request.state == PermissionRequestState::Pending
                    && request.input_revision == session.input_revision
                    && !handed_off.contains(&request.request_id)
                {
                    let target = desk_diagnose_core::permission_grant::permission_device_id(
                        &session, request,
                    );
                    if target.is_empty()
                        && !desk_diagnose_core::agent_policy::is_targetless_permission(
                            &session, request,
                        )
                    {
                        continue;
                    }
                    if !desk_diagnose_core::approval_review::requires_owner_decision(request) {
                        let delegation = decode(&row)?;
                        for item in &request.items {
                            if let Ok(source) =
                                desk_diagnose_core::approval_review::permission_review_source_id(
                                    &request.request_id,
                                    &item.item_id,
                                )
                            {
                                let tracking=desk_diagnose_core::approval_observation::ReviewTracking::queued(&row.actor_id.clone(),&row.device_id,&session.conversation_id,&row.conversation_id,&delegation.delegation_id,delegation.revision,"permission_item",&source,now_unix_ms as i64);
                                crate::approval_metrics::submit(&tracking,desk_diagnose_core::model_observability::ObservationPhase::Started,0,now_unix_ms as i64);
                            }
                        }
                    }
                    pending.push(PendingPermissionReview {
                        conversation_id: session.conversation_id.clone(),
                        owner_id: row.actor_id.clone(),
                        device_id: row.device_id.clone(),
                        target_device_id: target.to_owned(),
                        request_id: request.request_id.clone(),
                        kind: PendingRequestKind::Permission,
                    });
                }
            }
        }
    }
    Ok((pending, next))
}

/// Rebuild the reviewer-facing authorization snapshot from durable decisions
/// and grants, never from a historical tool-result string. The target request
/// is mandatory; recent other requests are included only while the bounded
/// reviewer context has room for complete per-item facts.
pub(crate) async fn permission_authority_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    target_request_id: &str,
    readiness_revision: u64,
    now_unix_ms: u64,
) -> Result<Vec<ApprovalAuthorityFact>, DbErr> {
    use desk_diagnose_core::permission_grant::permission_device_id;

    let target = session
        .permission_requests
        .iter()
        .find(|request| request.request_id == target_request_id)
        .ok_or_else(|| invalid())?;
    let target_device_id = permission_device_id(session, target);
    let grants = crate::capability_grant_store::SignalCapabilityGrantStore::list_for_subject_on(
        txn,
        &session.conversation_id,
        &session.actor_id,
        target_device_id,
    )
    .await?;
    let mut facts = permission_request_authority_on(
        txn,
        session,
        target,
        &grants,
        readiness_revision,
        now_unix_ms,
    )
    .await?;
    if facts.len() > MAX_APPROVAL_REFERENCES {
        return Err(invalid());
    }
    for request in session.permission_requests.iter().rev() {
        // The current device's readiness revision only describes its own grants.
        if request.request_id == target_request_id
            || permission_device_id(session, request) != target_device_id
        {
            continue;
        }
        if facts.len().saturating_add(request.items.len()) > MAX_APPROVAL_REFERENCES {
            continue;
        }
        facts.extend(
            permission_request_authority_on(
                txn,
                session,
                request,
                &grants,
                readiness_revision,
                now_unix_ms,
            )
            .await?,
        );
    }
    Ok(facts)
}

async fn permission_request_authority_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request: &desk_diagnose_core::dynamic_run::PermissionRequest,
    grants: &[desk_agent_protocol::capability_grant::CapabilityGrant],
    readiness_revision: u64,
    now_unix_ms: u64,
) -> Result<Vec<ApprovalAuthorityFact>, DbErr> {
    let rows = agent_run_event::Entity::find()
        .filter(agent_run_event::Column::RunId.eq(&session.conversation_id))
        .filter(agent_run_event::Column::Kind.eq(AgentRunEventKind::PermissionDecided.as_str()))
        .filter(agent_run_event::Column::CorrelationId.eq(&request.request_id))
        .all(txn)
        .await?;
    if rows.len() > 1 {
        return Err(invalid());
    }
    let decision = rows
        .first()
        .map(|row| {
            serde_json::from_str::<PermissionDecidedEvent>(&row.payload_json).map_err(|_| invalid())
        })
        .transpose()?;
    project_permission_authority(
        &session.conversation_id,
        &session.actor_id,
        desk_diagnose_core::permission_grant::permission_device_id(session, request),
        request,
        decision.as_ref(),
        grants,
        now_unix_ms,
        readiness_revision,
    )
    .map_err(|_| invalid())
}

/// Check each key independently. Ordered batch decisions are never attributed to their steps.
pub(crate) async fn review_limit_reached(
    txn: &DatabaseTransaction,
    keys: &desk_diagnose_core::approval_review::denial::DenialKeys,
) -> Result<bool, DbErr> {
    use desk_diagnose_core::approval_review::{
        APPROVAL_REVIEW_STATUS_DENIED, denial::MAX_REVIEW_DENIALS_PER_ACTION,
    };
    use review_row::Column;
    let counts: Vec<i64> = review_row::Entity::find()
        .select_only()
        .column_as(Column::Id.count(), "denials")
        .filter(Column::Status.eq(APPROVAL_REVIEW_STATUS_DENIED))
        .filter(
            Column::DenialKey
                .is_in(std::iter::once(keys.reviewed.clone()).chain(keys.steps.iter().cloned())),
        )
        .group_by(Column::DenialKey)
        .into_tuple()
        .all(txn)
        .await?;
    Ok(counts
        .into_iter()
        .any(|count| count >= MAX_REVIEW_DENIALS_PER_ACTION))
}

/// Claim and reserve one exact item in a single local write transaction. A
/// duplicate candidate is never redialed: if an earlier dial outcome is unknown,
/// recovery charges the reservation and hands the item to the owner.
#[allow(clippy::too_many_arguments)]
pub async fn claim_permission_review(
    db: &DatabaseConnection,
    candidate: &desk_diagnose_core::approval_review::ApprovalReviewCandidate,
    registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
    surface: desk_agent_protocol::capability_provider::ProductSurface,
    lease_owner: &str,
    readiness_revision: u64,
    now_unix_ms: u64,
) -> Result<Option<ClaimedPermissionReview>, ReviewStartError> {
    use desk_diagnose_core::approval_review::{APPROVAL_REVIEW_STATUS_REVIEWING, candidate_sha256};
    candidate.validate().map_err(|_| invalid())?;
    if lease_owner.trim().is_empty()
        || lease_owner.len() > 256
        || lease_owner.chars().any(char::is_control)
        || (readiness_revision == 0
            && !matches!(
                candidate.source,
                desk_diagnose_core::approval_review::ApprovalSource::GoalProposal { .. }
                    | desk_diagnose_core::approval_review::ApprovalSource::ScheduleProposal { .. }
                    | desk_diagnose_core::approval_review::ApprovalSource::SkillProposal { .. }
            ))
        || now_unix_ms >= candidate.expires_at_unix_ms
    {
        return Err(invalid().into());
    }
    let candidate_digest = candidate_sha256(candidate).map_err(|_| invalid())?;
    let txn = crate::db::begin_write(db, delegation_row::Entity).await?;
    let (session_row, session) = session_on(
        &txn,
        &candidate.conversation_id,
        &candidate.owner_id,
        &candidate.device_id,
    )
    .await?;
    if !review_mode_current_on(&txn, &session).await? {
        return Ok(None);
    }
    if let desk_diagnose_core::approval_review::ApprovalSource::PermissionItem {
        request_id, ..
    } = &candidate.source
    {
        let request = session
            .permission_requests
            .iter()
            .find(|request| &request.request_id == request_id)
            .ok_or_else(invalid)?;
        check_permission_target_on(&txn, &session, request).await?;
    }
    if let Some(existing) = review_row::Entity::find()
        .filter(review_row::Column::CandidateId.eq(&candidate.candidate_id))
        .one(&txn)
        .await?
    {
        if existing.conversation_id != candidate.conversation_id
            || existing.actor_id != candidate.owner_id
            || existing.device_id != candidate.device_id
            || existing.delegation_id != candidate.delegation_id
            || existing.action_sha256 != candidate.action_sha256
            || existing.candidate_sha256 != candidate_digest
        {
            return Err(invalid().into());
        }
        txn.commit().await?;
        crate::approval_metrics::committed(db, &candidate.candidate_id);
        return Ok(None);
    }
    let config = crate::approval_model_provider::load(&txn).await?;
    let destination = config.destination_identity().map_err(|_| {
        ReviewStartError::Unavailable(
            desk_diagnose_core::approval_observation::ReviewReason::Configuration,
        )
    })?;
    let delegation_row = delegation_row::Entity::find()
        .filter(delegation_row::Column::DelegationId.eq(&candidate.delegation_id))
        .filter(
            delegation_row::Column::ConversationId
                .eq(session.approval_delegation_conversation_id()),
        )
        .filter(delegation_row::Column::ActorId.eq(&candidate.owner_id))
        .filter(delegation_row::Column::DeviceId.eq(&candidate.device_id))
        .one(&txn)
        .await?
        .ok_or_else(|| invalid())?;
    let mut delegation = decode(&delegation_row)?;
    let authorized = desk_diagnose_core::future::send_phase(|| {
        authorize_claim_on(
            &txn,
            candidate,
            &session,
            &delegation,
            &destination,
            registry,
            surface,
            readiness_revision,
            now_unix_ms,
        )
    })
    .await?;
    let denial_keys =
        desk_diagnose_core::approval_review::denial::DenialKeys::for_candidate(&session, candidate);
    if desk_diagnose_core::future::send_phase(|| review_limit_reached(&txn, &denial_keys)).await? {
        use desk_diagnose_core::approval_observation::ReviewReason;
        use desk_diagnose_core::approval_review::ApprovalSource;
        if let ApprovalSource::DirectoryProposal { request_id } = &candidate.source {
            let (code, reason) = desk_diagnose_core::approval_review::system_review_reason(
                ReviewReason::RepeatedAction,
            );
            let decision = desk_diagnose_core::directory_review::DirectoryDecision {
                source: PermissionDecisionSource::SystemDecision {
                    reason_code: code.into(),
                    reason: reason.into(),
                },
                reason: reason.into(),
                candidate_id: None,
            };
            save_directory_decision_on(
                &txn,
                &session_row,
                &session,
                request_id,
                false,
                decision,
                None,
                now_unix_ms,
            )
            .await?;
            if let Some(identity) = session.agent_role.subagent() {
                desk_agent_data_store::agent_view_clock::bump_on(
                    &txn,
                    &identity.root_conversation_id,
                )
                .await?;
            }
            txn.commit().await?;
            return Ok(None);
        }
        if let Some(reference) = candidate.source.proposal_ref() {
            let assets = crate::agent_skills::assets::SignalSkillAssetPort::default();
            desk_diagnose_core::future::send_phase(|| {
                desk_agent_data_store::proposal_review::reject_repeated_on(
                    &crate::schedule_store::SignalScheduleHost,
                    &txn,
                    &session,
                    &reference,
                    &assets,
                )
            })
            .await
            .map_err(schedule_error)?;
            txn.commit().await?;
            return Ok(None);
        }
        return Err(ReviewStartError::Unavailable(ReviewReason::RepeatedAction));
    }
    let reserved_tokens = desk_diagnose_core::approval_usage::reviewer_token_reservation(
        &authorized
            .model_request_for_attempt(candidate, &Default::default())
            .map_err(|_| invalid())?,
        u64::try_from(config.gateway.max_context_tokens.ok_or_else(|| invalid())?)
            .map_err(|_| invalid())?,
        u64::try_from(config.gateway.runtime_max_output_tokens).map_err(|_| invalid())?,
    )
    .ok_or_else(|| invalid())?;
    if matches!(
        candidate.source,
        desk_diagnose_core::approval_review::ApprovalSource::GoalProposal { .. }
    ) {
        crate::agent_subagent_store::check_goal_review_funding_on(&txn, &session, reserved_tokens)
            .await?;
    }
    delegation.reserve_tokens(reserved_tokens).map_err(|_| {
        ReviewStartError::Unavailable(
            desk_diagnose_core::approval_observation::ReviewReason::Budget,
        )
    })?;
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
        .filter(delegation_row::Column::Id.eq(delegation_row.id))
        .filter(delegation_row::Column::Version.eq(delegation_row.version))
        .filter(delegation_row::Column::Status.eq("active"))
        .exec(&txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid().into());
    }
    let lease_deadline_unix_ms = now_unix_ms
        .saturating_add(desk_diagnose_core::approval_review::APPROVAL_REVIEW_LEASE_MS)
        .min(candidate.expires_at_unix_ms);
    let (source_kind, source_id) = match &candidate.source {
        desk_diagnose_core::approval_review::ApprovalSource::PermissionItem {
            request_id,
            item_id,
        } => (
            APPROVAL_REVIEW_SOURCE_PERMISSION_ITEM,
            permission_review_source_id(request_id, item_id).map_err(|_| invalid())?,
        ),
        desk_diagnose_core::approval_review::ApprovalSource::GoalProposal { request_id } => {
            ("goal_proposal", request_id.clone())
        }
        desk_diagnose_core::approval_review::ApprovalSource::DirectoryProposal { request_id } => {
            ("directory_proposal", request_id.clone())
        }
        desk_diagnose_core::approval_review::ApprovalSource::ScheduleProposal { schedule_id } => {
            ("schedule_proposal", schedule_id.clone())
        }
        desk_diagnose_core::approval_review::ApprovalSource::SkillProposal { proposal_id } => {
            ("skill_proposal", proposal_id.clone())
        }
        _ => return Err(invalid().into()),
    };
    review_row::ActiveModel {
        candidate_id: Set(candidate.candidate_id.clone()),
        conversation_id: Set(candidate.conversation_id.clone()),
        actor_id: Set(candidate.owner_id.clone()),
        device_id: Set(candidate.device_id.clone()),
        delegation_id: Set(candidate.delegation_id.clone()),
        model_config_revision: Set(as_i64(
            u64::try_from(config.configuration_revision).map_err(|_| invalid())?,
        )?),
        source_kind: Set(source_kind.into()),
        source_id: Set(source_id),
        denial_key: Set(Some(denial_keys.reviewed)),
        action_sha256: Set(candidate.action_sha256.clone()),
        candidate_sha256: Set(candidate_digest),
        decision_json: Set(None),
        status: Set(APPROVAL_REVIEW_STATUS_REVIEWING.into()),
        lease_epoch: Set(1),
        lease_owner: Set(Some(lease_owner.to_owned())),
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
        &destination,
        &authorized,
        reserved_tokens,
        u64::try_from(config.gateway.runtime_max_output_tokens).map_err(|_| invalid())?,
        i64::try_from(now_unix_ms).map_err(|_| invalid())?,
    )
    .await?;
    txn.commit().await?;
    Ok(Some(ClaimedPermissionReview {
        statistics: std::sync::Arc::new(std::sync::Mutex::new(
            desk_diagnose_core::approval_observation::ReviewTracking::new(
                &call_authority,
                now_unix_ms as i64,
            ),
        )),
        call_authority,
        delegation_call,
        candidate_id: candidate.candidate_id.clone(),
        lease_epoch: 1,
        lease_owner: lease_owner.to_owned(),
        lease_deadline_unix_ms,
        model_destination: destination,
        model_config_revision: u64::try_from(config.configuration_revision)
            .map_err(|_| invalid())?,
        authorized,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn authorize_claim_on(
    txn: &DatabaseTransaction,
    candidate: &desk_diagnose_core::approval_review::ApprovalReviewCandidate,
    session: &PersistedAgentSession,
    delegation: &ApprovalDelegation,
    destination: &desk_agent_protocol::data_lineage::DestinationIdentity,
    registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
    surface: desk_agent_protocol::capability_provider::ProductSurface,
    readiness_revision: u64,
    now_unix_ms: u64,
) -> Result<desk_diagnose_core::approval_egress::AuthorizedApprovalReview, ReviewStartError> {
    use desk_diagnose_core::approval_egress::authorize_permission_review_egress;
    let goal_row = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(&candidate.conversation_id))
        .filter(goal_row::Column::ActorId.eq(&candidate.owner_id))
        .filter(goal_row::Column::DeviceId.eq(&candidate.device_id))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(txn)
        .await?;
    let goal = goal_row
        .as_ref()
        .map(crate::agent_goal_store::decode)
        .transpose()?;
    let authorized =
        if let desk_diagnose_core::approval_review::ApprovalSource::GoalProposal { request_id } =
            &candidate.source
        {
            let (request, policy) = goal_review_input_on(txn, session, request_id).await?;
            if !crate::agent_goal_open_store::current_model_binding_on(txn, &request)
                .await
                .is_ok_and(|binding| request.model_binding.follows(&binding))
            {
                return Err(ReviewStartError::Unavailable(
                    desk_diagnose_core::approval_observation::ReviewReason::Configuration,
                ));
            }

            desk_diagnose_core::goal_review::authorize(
                candidate,
                session,
                &request,
                &policy,
                goal.as_ref(),
                delegation,
                destination,
                now_unix_ms,
            )
            .map_err(|_| {
                ReviewStartError::Unavailable(
                    desk_diagnose_core::approval_observation::ReviewReason::Policy,
                )
            })?
        } else if let Some(reference) = candidate.source.proposal_ref() {
            let proposal = crate::schedule_store::review_proposal_on(txn, session, &reference)
                .await
                .map_err(schedule_error)?
                .ok_or_else(invalid)?;
            proposal
                .authorize(candidate, session, delegation, destination, now_unix_ms)
                .map_err(|_| {
                    ReviewStartError::Unavailable(
                        desk_diagnose_core::approval_observation::ReviewReason::Policy,
                    )
                })?
        } else if matches!(
            candidate.source,
            desk_diagnose_core::approval_review::ApprovalSource::DirectoryProposal { .. }
        ) {
            desk_diagnose_core::directory_review::authorize(
                candidate,
                session,
                goal.as_ref(),
                delegation,
                destination,
                now_unix_ms,
            )
            .map_err(|_| {
                ReviewStartError::Unavailable(
                    desk_diagnose_core::approval_observation::ReviewReason::Policy,
                )
            })?
        } else {
            let request = session
                .permission_requests
                .iter()
                .find(|request| {
                    matches!(&candidate.source,
            desk_diagnose_core::approval_review::ApprovalSource::PermissionItem { request_id, .. }
                if request_id == &request.request_id)
                })
                .ok_or_else(|| invalid())?;
            let item_id = match &candidate.source {
                desk_diagnose_core::approval_review::ApprovalSource::PermissionItem {
                    item_id,
                    ..
                } => item_id,
                _ => return Err(invalid().into()),
            };
            let item = request
                .items
                .iter()
                .find(|item| &item.item_id == item_id)
                .ok_or_else(|| invalid())?;
            let (descriptor, risk) =
                desk_diagnose_core::approval_review::trusted_permission_descriptor(
                    registry, item, surface,
                )
                .map_err(|_| invalid())?;
            if candidate.descriptor_json != descriptor || candidate.risk != risk {
                return Err(invalid().into());
            }
            if !desk_diagnose_core::approval_review::current_permission_authority_matches(
                candidate,
                &permission_authority_on(
                    txn,
                    session,
                    &request.request_id,
                    readiness_revision,
                    now_unix_ms,
                )
                .await?,
            ) {
                return Err(invalid().into());
            }
            let records = secret_records_on(txn, session, candidate).await?;
            authorize_permission_review_egress(
                candidate,
                session,
                request,
                goal.as_ref(),
                delegation,
                destination,
                now_unix_ms,
                &records,
            )
            .map_err(|_| {
                ReviewStartError::Unavailable(
                    desk_diagnose_core::approval_observation::ReviewReason::Policy,
                )
            })?
        };
    let mut authorized = authorized;
    let (scope, _) = session.agent_role.secret_scope(&session.conversation_id);
    authorized.known_secrets = desk_diagnose_core::future::boxed(|| {
        crate::agent_secrets::known_for(txn, &session.actor_id, scope)
    })
    .await
    .map_err(|_| invalid())?;
    Ok(authorized)
}

/// The current source records of the secrets a candidate quotes. A record
/// that no longer exists makes the review unavailable.
pub(crate) async fn secret_records_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    candidate: &desk_diagnose_core::approval_review::ApprovalReviewCandidate,
) -> Result<Vec<desk_diagnose_core::approval_review::SecretSourceRecord>, ReviewStartError> {
    let refs: Vec<&str> = candidate
        .context
        .secret_sources
        .iter()
        .map(|source| source.secret_ref.as_str())
        .collect();
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    crate::agent_secrets::source_records_on(txn, session, &refs)
        .await?
        .ok_or(ReviewStartError::Unavailable(
            desk_diagnose_core::approval_observation::ReviewReason::SourceChanged,
        ))
}

/// Charge one claimed review and record its bounded verdict. An approve row is
/// not a grant: the entire permission request is committed only after every
/// item has a current final review in the permission-decision transaction.
#[allow(clippy::too_many_arguments)]
pub async fn settle_permission_review(
    db: &DatabaseConnection,
    candidate: &desk_diagnose_core::approval_review::ApprovalReviewCandidate,
    lease_owner: &str,
    lease_epoch: u64,
    decision: Option<&desk_diagnose_core::approval_review::ApprovalReviewDecision>,
    actual_tokens: Option<u64>,
    readiness_revision: u64,
    now_unix_ms: u64,
    tracking: Option<desk_diagnose_core::approval_observation::ReviewTracking>,
) -> Result<String, DbErr> {
    use desk_diagnose_core::approval_review::{
        APPROVAL_REVIEW_STATUS_DENIED, APPROVAL_REVIEW_STATUS_EXPIRED,
        APPROVAL_REVIEW_STATUS_REVIEWING, APPROVAL_REVIEW_STATUS_UNAVAILABLE, ApprovalVerdict,
        candidate_sha256,
    };
    candidate.validate().map_err(|_| invalid())?;
    let candidate_digest = candidate_sha256(candidate).map_err(|_| invalid())?;
    let txn = crate::db::begin_write(db, review_row::Entity).await?;
    let row = review_row::Entity::find()
        .filter(review_row::Column::CandidateId.eq(&candidate.candidate_id))
        .one(&txn)
        .await?
        .ok_or_else(|| invalid())?;
    if row.status != APPROVAL_REVIEW_STATUS_REVIEWING
        || row.lease_owner.as_deref() != Some(lease_owner)
        || row.lease_epoch != as_i64(lease_epoch)?
        || row.candidate_sha256 != candidate_digest
        || row.action_sha256 != candidate.action_sha256
        || row.expires_at != as_i64(candidate.expires_at_unix_ms)?
        || row.reserved_tokens <= 0
    {
        return Err(invalid());
    }
    let (session_row, session) = session_on(
        &txn,
        &candidate.conversation_id,
        &candidate.owner_id,
        &candidate.device_id,
    )
    .await?;
    let stored = delegation_row::Entity::find()
        .filter(delegation_row::Column::DelegationId.eq(&candidate.delegation_id))
        .one(&txn)
        .await?
        .ok_or_else(|| invalid())?;
    let mut delegation = decode(&stored)?;
    let (authorized, reviewed_proposal) = desk_diagnose_core::future::send_phase(|| {
        check_settlement_source_on(
            &txn,
            candidate,
            &row,
            &session_row,
            &session,
            &delegation,
            readiness_revision,
            now_unix_ms,
        )
    })
    .await?;
    let now_i64 = as_i64(now_unix_ms)?;
    let expired = now_unix_ms >= candidate.expires_at_unix_ms
        || row
            .lease_deadline
            .is_some_and(|deadline| deadline <= now_i64);
    let physical = desk_diagnose_core::future::send_phase(|| {
        crate::agent_subagent_store::settle_review_call_on(&txn, &row, actual_tokens, now_i64)
    })
    .await?;
    let actual_tokens = physical.tokens;
    let accounted = physical.settlement(row.reserved_tokens)?;
    let usage_in_bounds = actual_tokens.is_none_or(|used| used <= row.reserved_tokens as u64);
    let valid_decision = physical.dispatched
        && decision.is_some_and(|review| review.validate_for(candidate).is_ok());
    if valid_decision {
        crate::approval_attempt::record_response_on(&txn, &row, true, None).await?;
    }
    let status = if expired {
        APPROVAL_REVIEW_STATUS_EXPIRED
    } else if !authorized || !usage_in_bounds || !valid_decision {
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
    let recorded_decision = if valid_decision && usage_in_bounds {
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
    } else if !authorized {
        Some(desk_diagnose_core::approval_observation::ReviewReason::SourceChanged)
    } else if !usage_in_bounds {
        Some(desk_diagnose_core::approval_observation::ReviewReason::Budget)
    } else {
        None
    };
    let statistics_json = crate::approval_metrics::settled_json(
        &row,
        tracking,
        status,
        observation_reason,
        now_unix_ms as i64,
    );
    let directory_failure = statistics_json
        .as_deref()
        .and_then(|value| {
            serde_json::from_str::<desk_diagnose_core::approval_observation::ReviewTracking>(value)
                .ok()
        })
        .and_then(|value| value.snapshot.reason);
    let changed = review_row::Entity::update_many()
        .col_expr(
            review_row::Column::StatisticsJson,
            Expr::value(statistics_json),
        )
        .col_expr(review_row::Column::Status, Expr::value(status))
        .col_expr(
            review_row::Column::DecisionJson,
            Expr::value(recorded_decision),
        )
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
        .filter(review_row::Column::LeaseOwner.eq(lease_owner))
        .exec(&txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    desk_diagnose_core::future::send_phase(|| {
        commit_directory_on(
            &txn,
            &row,
            status,
            decision,
            Some(candidate),
            directory_failure,
            now_unix_ms,
        )
    })
    .await?;
    desk_diagnose_core::future::send_phase(|| {
        commit_goal_on(&txn, &row, status, decision, directory_failure, now_unix_ms)
    })
    .await?;
    // Only a final AI verdict decides a proposal; otherwise the owner decides it.
    let mut unlink_skill_asset_keys = Vec::new();
    if let Some(proposal) = reviewed_proposal
        && let Some(review) = decision
        && matches!(
            status,
            APPROVAL_REVIEW_STATUS_APPROVED | APPROVAL_REVIEW_STATUS_DENIED
        )
    {
        let reason = desk_diagnose_core::proposal_review::provenance::AiDecisionReason::from_review(
            review, candidate,
        );
        unlink_skill_asset_keys = desk_diagnose_core::future::send_phase(|| {
            crate::schedule_store::decide_by_ai_on(
                &txn,
                &candidate.owner_id,
                &proposal,
                status == APPROVAL_REVIEW_STATUS_APPROVED,
                &reason,
            )
        })
        .await
        .map_err(schedule_error)?;
    }
    if row.delegation_reservation_id.is_some() {
        desk_agent_data_store::agent_view_clock::bump_on(&txn, &row.conversation_id).await?;
    }
    txn.commit().await?;
    crate::agent_skills::assets::unlink_asset_keys(db, None, &unlink_skill_asset_keys).await;
    crate::approval_metrics::committed(db, &candidate.candidate_id);
    Ok(status.to_owned())
}

#[allow(clippy::too_many_arguments)]
async fn check_settlement_source_on(
    txn: &DatabaseTransaction,
    candidate: &desk_diagnose_core::approval_review::ApprovalReviewCandidate,
    row: &review_row::Model,
    session_row: &agent_session::Model,
    session: &PersistedAgentSession,
    delegation: &ApprovalDelegation,
    readiness_revision: u64,
    now_unix_ms: u64,
) -> Result<
    (
        bool,
        Option<desk_diagnose_core::proposal_review::ReviewedProposal>,
    ),
    DbErr,
> {
    use desk_diagnose_core::approval_egress::validate_permission_review_current;
    use desk_diagnose_core::approval_review::ApprovalSource;
    let goal_row = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(&candidate.conversation_id))
        .filter(goal_row::Column::ActorId.eq(&candidate.owner_id))
        .filter(goal_row::Column::DeviceId.eq(&candidate.device_id))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(txn)
        .await?;
    let goal = goal_row
        .as_ref()
        .map(crate::agent_goal_store::decode)
        .transpose()?;
    let request = match &candidate.source {
        ApprovalSource::PermissionItem { request_id, .. } => session
            .permission_requests
            .iter()
            .find(|request| &request.request_id == request_id),
        _ => None,
    };
    let config = crate::approval_model_provider::load(txn).await?;
    let model_revision_matches = config.configuration_revision == row.model_config_revision;
    let authority_matches = match request {
        Some(request) if readiness_revision != 0 => permission_authority_on(
            txn,
            session,
            &request.request_id,
            readiness_revision,
            now_unix_ms,
        )
        .await
        .is_ok_and(|facts| {
            desk_diagnose_core::approval_review::current_permission_authority_matches(
                candidate, &facts,
            )
        }),
        _ => false,
    };
    let mut reviewed_proposal = None;
    let authorized = if let ApprovalSource::GoalProposal { request_id } = &candidate.source {
        match goal_review_input_on(txn, session, request_id).await {
            Ok((request, policy)) => {
                crate::agent_goal_open_store::current_model_binding_on(txn, &request)
                    .await
                    .is_ok_and(|binding| request.model_binding.follows(&binding))
                    && model_revision_matches
                    && desk_diagnose_core::goal_review::validate_current(
                        candidate,
                        session,
                        &request,
                        &policy,
                        goal.as_ref(),
                        delegation,
                        now_unix_ms,
                    )
                    .is_ok()
            }
            Err(_) => false,
        }
    } else if let Some(reference) = candidate.source.proposal_ref() {
        // The proposing turn ended paused on the proposal; no new claim since.
        let lease_current = u64::try_from(session_row.lease_token).ok()
            == Some(session.lease_token)
            && !session.turn_state.is_active();
        let proposal = crate::schedule_store::review_proposal_on(txn, session, &reference)
            .await
            .map_err(schedule_error)?;
        reviewed_proposal = proposal.clone();
        lease_current
            && model_revision_matches
            && proposal.is_some_and(|proposal| {
                proposal
                    .validate_current(candidate, session, delegation, now_unix_ms)
                    .is_ok()
            })
    } else if matches!(candidate.source, ApprovalSource::DirectoryProposal { .. }) {
        // The requesting turn ended paused on the request; no new claim since.
        let lease_current = u64::try_from(session_row.lease_token).ok()
            == Some(session.lease_token)
            && !session.turn_state.is_active()
            && crate::agent_subagent_store::shared_approval_current_on(
                txn,
                session,
                as_i64(now_unix_ms)?,
            )
            .await?;

        lease_current
            && config
                .destination_identity()
                .ok()
                .filter(|_| model_revision_matches)
                .is_some_and(|_destination| {
                    desk_diagnose_core::directory_review::validate_current(
                        candidate,
                        session,
                        goal.as_ref(),
                        delegation,
                        now_unix_ms,
                    )
                    .is_ok()
                })
    } else {
        match (request, config.destination_identity()) {
            (Some(request), Ok(_destination)) if model_revision_matches => {
                authority_matches
                    && validate_permission_review_current(
                        candidate,
                        session,
                        request,
                        goal.as_ref(),
                        delegation,
                        now_unix_ms,
                    )
                    .is_ok()
            }
            _ => false,
        }
    };
    Ok((authorized, reviewed_proposal))
}

/// A crashed or timed-out reviewer cannot redial the same candidate. Preserve
/// unknown sent usage, release proven unsent allocations and close the verdict
/// lease. Late usage remains accounting evidence, never a renewed verdict.
pub async fn expire_review_leases(
    db: &DatabaseConnection,
    now_unix_ms: u64,
    limit: u64,
) -> Result<u64, DbErr> {
    use desk_diagnose_core::approval_review::{
        APPROVAL_REVIEW_STATUS_EXPIRED, APPROVAL_REVIEW_STATUS_REVIEWING,
        APPROVAL_REVIEW_STATUS_UNAVAILABLE,
    };
    let now = as_i64(now_unix_ms)?;
    let rows = review_row::Entity::find()
        .filter(review_row::Column::Status.eq(APPROVAL_REVIEW_STATUS_REVIEWING))
        .filter(review_row::Column::LeaseDeadline.lte(now))
        .order_by_asc(review_row::Column::LeaseDeadline)
        .order_by_asc(review_row::Column::Id)
        .limit(limit.min(64))
        .all(&db.read())
        .await?;
    let mut settled = 0;
    for snapshot in rows {
        let txn = crate::db::begin_write(db, review_row::Entity).await?;
        let Some(row) = review_row::Entity::find_by_id(snapshot.id)
            .one(&txn)
            .await?
        else {
            continue;
        };
        if row.status != APPROVAL_REVIEW_STATUS_REVIEWING
            || row.lease_deadline.is_none_or(|deadline| deadline > now)
        {
            continue;
        }
        let Some(stored) = delegation_row::Entity::find()
            .filter(delegation_row::Column::DelegationId.eq(&row.delegation_id))
            .filter(delegation_row::Column::ActorId.eq(&row.actor_id))
            .one(&txn)
            .await?
            .filter(|stored| stored.device_id.is_empty() || stored.device_id == row.device_id)
        else {
            log::warn!(
                "[approval] skipping expired review lease {} with missing/mismatched delegation {}",
                row.id,
                row.delegation_id
            );
            continue;
        };
        let Ok(mut delegation) = decode(&stored) else {
            log::warn!(
                "[approval] skipping expired review lease {} with undecodable delegation {}",
                row.id,
                row.delegation_id
            );
            continue;
        };
        if row.reserved_tokens <= 0 {
            log::warn!(
                "[approval] skipping expired review lease {} with non-positive reserved_tokens {}",
                row.id,
                row.reserved_tokens
            );
            continue;
        }
        let physical =
            crate::agent_subagent_store::settle_review_call_on(&txn, &row, None, now).await?;
        let accounted = physical.settlement(row.reserved_tokens)?;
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
            crate::agent_approval_usage::record_usage_on(&txn, &row, accounted, now).await?;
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
            .col_expr(delegation_row::Column::UpdatedAt, Expr::value(now))
            .filter(delegation_row::Column::Id.eq(stored.id))
            .filter(delegation_row::Column::Version.eq(stored.version))
            .exec(&txn)
            .await?;
        if changed.rows_affected != 1 {
            return Err(invalid());
        }
        let status = if row.expires_at <= now {
            APPROVAL_REVIEW_STATUS_EXPIRED
        } else {
            APPROVAL_REVIEW_STATUS_UNAVAILABLE
        };
        let reason = if delegation.status
            != desk_diagnose_core::approval_delegation::ApprovalDelegationStatus::Active
        {
            desk_diagnose_core::approval_observation::ReviewReason::Revoked
        } else if row.expires_at <= now {
            desk_diagnose_core::approval_observation::ReviewReason::CandidateExpired
        } else {
            desk_diagnose_core::approval_observation::ReviewReason::LeaseExpired
        };
        let statistics_json =
            crate::approval_metrics::settled_json(&row, None, status, Some(reason), now);
        let directory_failure = statistics_json
            .as_deref()
            .and_then(|value| {
                serde_json::from_str::<desk_diagnose_core::approval_observation::ReviewTracking>(
                    value,
                )
                .ok()
            })
            .and_then(|value| value.snapshot.reason);
        let changed = review_row::Entity::update_many()
            .col_expr(
                review_row::Column::StatisticsJson,
                Expr::value(statistics_json),
            )
            .col_expr(review_row::Column::Status, Expr::value(status))
            .col_expr(
                review_row::Column::LeaseOwner,
                Expr::value(Option::<String>::None),
            )
            .col_expr(
                review_row::Column::LeaseDeadline,
                Expr::value(Option::<i64>::None),
            )
            .col_expr(review_row::Column::UpdatedAt, Expr::value(now))
            .filter(review_row::Column::Id.eq(row.id))
            .filter(review_row::Column::Status.eq(APPROVAL_REVIEW_STATUS_REVIEWING))
            .filter(review_row::Column::LeaseEpoch.eq(row.lease_epoch))
            .exec(&txn)
            .await?;
        if changed.rows_affected != 1 {
            return Err(invalid());
        }
        commit_directory_on(
            &txn,
            &row,
            status,
            None,
            None,
            directory_failure,
            now_unix_ms,
        )
        .await?;
        commit_goal_on(&txn, &row, status, None, directory_failure, now_unix_ms).await?;
        if row.delegation_reservation_id.is_some() {
            desk_agent_data_store::agent_view_clock::bump_on(&txn, &row.conversation_id).await?;
        }
        txn.commit().await?;
        crate::approval_metrics::committed(db, &row.candidate_id);
        settled += 1;
    }
    Ok(settled)
}

/// The delegation `delegation_id` and the session's active goal binding, as
/// an AI-reviewed permission's grants are bound when they are issued.
pub(crate) async fn ai_grant_parent_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    delegation_id: &str,
) -> Result<(ApprovalDelegation, Option<(String, u64)>), DbErr> {
    let stored = delegation_row::Entity::find()
        .filter(delegation_row::Column::DelegationId.eq(delegation_id))
        .filter(
            delegation_row::Column::ConversationId
                .eq(session.approval_delegation_conversation_id()),
        )
        .filter(delegation_row::Column::ActorId.eq(&session.actor_id))
        .filter(delegation_row::Column::DeviceId.eq(&session.device_id))
        .one(txn)
        .await?
        .ok_or_else(|| invalid())?;
    let delegation = decode(&stored)?;
    let goal = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(&session.conversation_id))
        .filter(goal_row::Column::ActorId.eq(&session.actor_id))
        .filter(goal_row::Column::DeviceId.eq(&session.device_id))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(txn)
        .await?
        .as_ref()
        .map(crate::agent_goal_store::decode)
        .transpose()?;
    Ok((
        delegation,
        goal.map(|goal| (goal.goal_id, goal.goal_revision)),
    ))
}

pub(crate) struct ReviewedPermissionBatch {
    pub decisions: Vec<desk_diagnose_core::dynamic_run::PermissionDecisionItem>,
    pub source: PermissionDecisionSource,
    pub delegation: ApprovalDelegation,
    pub goal_binding: Option<(String, u64)>,
}

/// A competing coordinator must not turn an in-flight review into a fault
/// denial. The caller holds the session write transaction while checking this
/// before compiling a final automatic decision.
pub(crate) async fn has_live_permission_review_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request: &desk_diagnose_core::dynamic_run::PermissionRequest,
    now_unix_ms: u64,
) -> Result<bool, DbErr> {
    let source_ids = request
        .items
        .iter()
        .map(|item| permission_review_source_id(&request.request_id, &item.item_id))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid())?;
    if source_ids.is_empty() {
        return Ok(false);
    }
    Ok(review_row::Entity::find()
        .filter(review_row::Column::ConversationId.eq(&session.conversation_id))
        .filter(review_row::Column::ActorId.eq(&session.actor_id))
        .filter(review_row::Column::DeviceId.eq(&session.device_id))
        .filter(review_row::Column::SourceKind.eq(APPROVAL_REVIEW_SOURCE_PERMISSION_ITEM))
        .filter(review_row::Column::SourceId.is_in(source_ids))
        .filter(
            review_row::Column::Status
                .eq(desk_diagnose_core::approval_review::APPROVAL_REVIEW_STATUS_REVIEWING),
        )
        .filter(review_row::Column::LeaseDeadline.gt(as_i64(now_unix_ms)?))
        .one(txn)
        .await?
        .is_some())
}

/// Reconstruct every review from current rows inside the final permission
/// transaction. Historical model text and returned candidate objects alone are
/// never enough to issue grants.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reviewed_permission_batch_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request: &desk_diagnose_core::dynamic_run::PermissionRequest,
    candidates: &[desk_diagnose_core::approval_review::ApprovalReviewCandidate],
    unstarted_failures: &[desk_diagnose_core::dynamic_run::SystemPermissionDecisionEvidence],
    registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
    surface: desk_agent_protocol::capability_provider::ProductSurface,
    readiness_revision: u64,
    now_unix_ms: u64,
) -> Result<ReviewedPermissionBatch, DbErr> {
    use desk_diagnose_core::approval_egress::validate_permission_review_current;
    use desk_diagnose_core::approval_review::{
        ApprovalReviewDecision, ApprovalVerdict, candidate_sha256, permission_decision_from_reviews,
    };
    if candidates.len() != request.items.len() || candidates.is_empty() {
        return Err(invalid());
    }
    if !crate::agent_subagent_store::shared_approval_current_on(txn, session, as_i64(now_unix_ms)?)
        .await?
    {
        return Err(invalid());
    }
    if has_live_permission_review_on(txn, session, request, now_unix_ms).await? {
        return Err(DbErr::Custom(
            "AI permission review is still in progress".into(),
        ));
    }
    let first = &candidates[0];
    let stored = delegation_row::Entity::find()
        .filter(delegation_row::Column::DelegationId.eq(&first.delegation_id))
        .filter(
            delegation_row::Column::ConversationId
                .eq(session.approval_delegation_conversation_id()),
        )
        .filter(delegation_row::Column::ActorId.eq(&session.actor_id))
        .filter(delegation_row::Column::DeviceId.eq(&session.device_id))
        .one(txn)
        .await?
        .ok_or_else(|| invalid())?;
    let delegation = decode(&stored)?;
    let goal_row = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(&session.conversation_id))
        .filter(goal_row::Column::ActorId.eq(&session.actor_id))
        .filter(goal_row::Column::DeviceId.eq(&session.device_id))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(txn)
        .await?;
    let goal = goal_row
        .as_ref()
        .map(crate::agent_goal_store::decode)
        .transpose()?;
    let current_authority = permission_authority_on(
        txn,
        session,
        &request.request_id,
        readiness_revision,
        now_unix_ms,
    )
    .await?;
    let mut reviews = Vec::with_capacity(candidates.len());
    let mut failures = Vec::new();
    let mut model_revisions = std::collections::BTreeMap::new();
    for candidate in candidates {
        let item_id = match &candidate.source {
            desk_diagnose_core::approval_review::ApprovalSource::PermissionItem {
                item_id, ..
            } => item_id,
            _ => return Err(invalid()),
        };
        let item = request
            .items
            .iter()
            .find(|item| &item.item_id == item_id)
            .ok_or_else(|| invalid())?;
        let (descriptor, risk) =
            desk_diagnose_core::approval_review::trusted_permission_descriptor(
                registry, item, surface,
            )
            .map_err(|_| invalid())?;
        if candidate.descriptor_json != descriptor || candidate.risk != risk {
            return Err(invalid());
        }
        if !desk_diagnose_core::approval_review::current_permission_authority_matches(
            candidate,
            &current_authority,
        ) {
            return Err(invalid());
        }
        validate_permission_review_current(
            candidate,
            session,
            request,
            goal.as_ref(),
            &delegation,
            now_unix_ms,
        )
        .map_err(|_| invalid())?;
        let (request_id, item_id) = match &candidate.source {
            desk_diagnose_core::approval_review::ApprovalSource::PermissionItem {
                request_id,
                item_id,
            } => (request_id, item_id),
            _ => return Err(invalid()),
        };
        let row = review_row::Entity::find()
            .filter(review_row::Column::CandidateId.eq(&candidate.candidate_id))
            .filter(review_row::Column::ConversationId.eq(&session.conversation_id))
            .filter(review_row::Column::ActorId.eq(&session.actor_id))
            .filter(review_row::Column::DeviceId.eq(&session.device_id))
            .one(txn)
            .await?;
        let Some(row) = row else {
            let failure = unstarted_failures
                .iter()
                .find(|failure| {
                    failure.item_id == *item_id
                        && failure.candidate_id.as_deref() == Some(candidate.candidate_id.as_str())
                })
                .ok_or_else(|| invalid())?;
            failures.push(failure.clone());
            continue;
        };
        let expected_digest = candidate_sha256(candidate).map_err(|_| invalid())?;
        if row.delegation_id != delegation.delegation_id
            || row.model_config_revision <= 0
            || row.source_kind != APPROVAL_REVIEW_SOURCE_PERMISSION_ITEM
            || row.source_id
                != permission_review_source_id(request_id, item_id).map_err(|_| invalid())?
            || row.action_sha256 != candidate.action_sha256
            || row.candidate_sha256 != expected_digest
            || row.lease_owner.is_some()
            || row.lease_deadline.is_some()
            || row.expires_at != as_i64(candidate.expires_at_unix_ms)?
        {
            return Err(invalid());
        }
        if matches!(row.status.as_str(), "unavailable" | "expired") {
            let reason = row
                .statistics_json
                .as_deref()
                .and_then(|json| {
                    serde_json::from_str::<
                            desk_diagnose_core::approval_observation::ReviewTracking,
                        >(json)
                        .ok()
                })
                .and_then(|tracking| tracking.snapshot.reason)
                .unwrap_or(desk_diagnose_core::approval_observation::ReviewReason::Processing);
            let (reason_code, reason_text) =
                desk_diagnose_core::approval_review::system_review_reason(reason);
            failures.push(
                desk_diagnose_core::dynamic_run::SystemPermissionDecisionEvidence {
                    item_id: item_id.clone(),
                    candidate_id: Some(candidate.candidate_id.clone()),
                    reason_code: reason_code.into(),
                    reason: reason_text.into(),
                },
            );
            continue;
        }
        model_revisions.insert(
            candidate.candidate_id.clone(),
            u64::try_from(row.model_config_revision).map_err(|_| invalid())?,
        );
        let review: ApprovalReviewDecision =
            serde_json::from_str(row.decision_json.as_deref().ok_or_else(|| invalid())?)
                .map_err(|_| invalid())?;
        review.validate_for(candidate).map_err(|_| invalid())?;
        let status = match review.verdict {
            ApprovalVerdict::Approve => APPROVAL_REVIEW_STATUS_APPROVED,
            ApprovalVerdict::Deny => {
                desk_diagnose_core::approval_review::APPROVAL_REVIEW_STATUS_DENIED
            }
        };
        if row.status != status {
            return Err(invalid());
        }
        reviews.push(review);
    }
    let goal_binding = goal.map(|goal| (goal.goal_id, goal.goal_revision));
    let (decisions, source) = permission_decision_from_reviews(
        session,
        request,
        &delegation,
        candidates,
        &reviews,
        &failures,
        &model_revisions,
        goal_binding.clone(),
    )
    .map_err(|_| invalid())?;
    Ok(ReviewedPermissionBatch {
        decisions,
        source,
        delegation,
        goal_binding,
    })
}

/// Reconstruct the AI grant parent from current rows inside the dispatch
/// transaction. Grant payloads and historical tool text are never authority.
pub(crate) async fn current_grant_parent_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    grant: &desk_agent_protocol::capability_grant::CapabilityGrant,
    now_unix_ms: u64,
) -> Result<desk_agent_protocol::capability_grant::AiApprovalGrantProvenance, DbErr> {
    current_grant_parent_with_deadline_on(txn, session, grant, now_unix_ms)
        .await
        .map(|(provenance, _)| provenance)
}

pub(crate) async fn current_grant_parent_with_deadline_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    grant: &desk_agent_protocol::capability_grant::CapabilityGrant,
    now_unix_ms: u64,
) -> Result<
    (
        desk_agent_protocol::capability_grant::AiApprovalGrantProvenance,
        u64,
    ),
    DbErr,
> {
    use desk_agent_protocol::capability_grant::AiApprovalGrantProvenance;
    use desk_diagnose_core::approval_review::{ApprovalReviewDecision, ApprovalVerdict};
    let Some(parent) = grant.issued_by.ai_approval() else {
        return Err(invalid());
    };
    if session.surface != AgentSessionSurface::AiAgent
        || session.conversation_id != grant.run_id
        || session.actor_id != grant.actor_id
        || (session.device_id != grant.target_device_id
            && !(session.device_id.is_empty()
                && session.permission_requests.iter().any(|request| {
                    request.selected_device_id() == Some(grant.target_device_id.as_str())
                        && request.items.iter().any(|item| {
                            desk_diagnose_core::permission_grant::permission_item_grant_id(
                                &session.conversation_id,
                                request,
                                &item.item_id,
                            ) == grant.grant_id
                        })
                })))
    {
        return Err(invalid());
    }
    if !crate::agent_subagent_store::shared_approval_current_on(txn, session, as_i64(now_unix_ms)?)
        .await?
    {
        return Err(invalid());
    }
    let row = delegation_row::Entity::find()
        .filter(delegation_row::Column::DelegationId.eq(&parent.delegation_id))
        .filter(
            delegation_row::Column::ConversationId
                .eq(session.approval_delegation_conversation_id()),
        )
        .filter(delegation_row::Column::ActorId.eq(&session.actor_id))
        .filter(delegation_row::Column::DeviceId.eq(&session.device_id))
        .one(txn)
        .await?
        .ok_or_else(|| invalid())?;
    let delegation = decode(&row)?;
    let goal = current_goal_on(
        txn,
        &session.conversation_id,
        &session.actor_id,
        &session.device_id,
    )
    .await?;
    delegation
        .require_current_for_session(session)
        .map_err(|_| invalid())?;
    let event_row = agent_run_event::Entity::find()
        .filter(agent_run_event::Column::EventId.eq(&parent.decision_event_id))
        .filter(agent_run_event::Column::RunId.eq(&session.conversation_id))
        .filter(agent_run_event::Column::Kind.eq(AgentRunEventKind::PermissionDecided.as_str()))
        .one(txn)
        .await?
        .ok_or_else(|| invalid())?;
    let event: PermissionDecidedEvent =
        serde_json::from_str(&event_row.payload_json).map_err(|_| invalid())?;
    event.validate().map_err(|_| invalid())?;
    let PermissionDecisionSource::AutomaticReview {
        delegation_id,
        delegation_revision,
        reviews,
        ..
    } = &event.decision_source
    else {
        return Err(invalid());
    };
    if delegation_id != &delegation.delegation_id
        || *delegation_revision != delegation.revision
        || event.event.event_id != event_row.event_id
        || event.event.run_id != session.conversation_id
        || event.request_input_revision != grant.input_revision
    {
        return Err(invalid());
    }
    let request = session
        .permission_requests
        .iter()
        .find(|request| request.request_id == event.request_id)
        .ok_or_else(|| invalid())?;
    if !matches!(
        request.state,
        desk_diagnose_core::dynamic_run::PermissionRequestState::Approved
            | desk_diagnose_core::dynamic_run::PermissionRequestState::PartiallyApproved
    ) || request.input_revision != grant.input_revision
        || request.state != event.resulting_state
    {
        return Err(invalid());
    }
    let item = request
        .items
        .iter()
        .find(|item| {
            desk_diagnose_core::permission_grant::permission_item_grant_id(
                &session.conversation_id,
                request,
                &item.item_id,
            ) == grant.grant_id
        })
        .ok_or_else(|| invalid())?;
    if item.provider_id != grant.provider_id
        || item.tool_name != grant.tool_name
        || item.expected_effect != grant.effect
        || !event.items.iter().any(|decision| {
            decision.item_id == item.item_id
                && matches!(decision.decision, PermissionItemDecision::Approve { .. })
        })
    {
        return Err(invalid());
    }
    let review = reviews
        .iter()
        .find(|review| review.item_id == item.item_id)
        .ok_or_else(|| invalid())?;
    let review_row = review_row::Entity::find()
        .filter(review_row::Column::CandidateId.eq(&review.candidate_id))
        .filter(review_row::Column::ConversationId.eq(&session.conversation_id))
        .filter(review_row::Column::ActorId.eq(&session.actor_id))
        .filter(review_row::Column::DeviceId.eq(&session.device_id))
        .filter(review_row::Column::DelegationId.eq(&delegation.delegation_id))
        .one(txn)
        .await?
        .ok_or_else(|| invalid())?;
    let expected_candidate = permission_review_candidate_id(
        &delegation.delegation_id,
        delegation.revision,
        &request.request_id,
        &item.item_id,
        &review_row.action_sha256,
    )
    .map_err(|_| invalid())?;
    let expected_source =
        permission_review_source_id(&request.request_id, &item.item_id).map_err(|_| invalid())?;
    let decision: ApprovalReviewDecision = serde_json::from_str(
        review_row
            .decision_json
            .as_deref()
            .ok_or_else(|| invalid())?,
    )
    .map_err(|_| invalid())?;
    if review_row.model_config_revision
        != i64::try_from(review.model_config_revision).map_err(|_| invalid())?
        || review_row.status != APPROVAL_REVIEW_STATUS_APPROVED
        || review_row.source_kind != APPROVAL_REVIEW_SOURCE_PERMISSION_ITEM
        || review_row.source_id != expected_source
        || review_row.expires_at <= i64::try_from(now_unix_ms).map_err(|_| invalid())?
        || review_row.candidate_id != expected_candidate
        || u64::try_from(review_row.expires_at).map_err(|_| invalid())?
            != review.candidate_expires_at_unix_ms
        || decision.candidate_id != review.candidate_id
        || decision.verdict != ApprovalVerdict::Approve
        || decision.reason_code != review.reason_code
        || decision.reason != review.reason
    {
        return Err(invalid());
    }
    let review_expires = u64::try_from(review_row.expires_at).map_err(|_| invalid())?;
    let valid_until = goal.as_ref().map_or(review_expires, |(_, _, deadline)| {
        review_expires.min(*deadline)
    });
    if valid_until <= now_unix_ms {
        return Err(invalid());
    }
    Ok((
        AiApprovalGrantProvenance {
            delegation_id: delegation.delegation_id,
            delegation_revision: delegation.revision,
            model_config_revision: u64::try_from(review_row.model_config_revision)
                .map_err(|_| invalid())?,
            candidate_id: review.candidate_id.clone(),
            decision_event_id: event.event.event_id,
            goal_id: goal.as_ref().map(|(id, _, _)| id.clone()),
            goal_revision: goal.as_ref().map(|(_, revision, _)| *revision),
        },
        valid_until,
    ))
}

fn schedule_error(error: crate::schedule_store::ScheduleStoreError) -> DbErr {
    match error {
        crate::schedule_store::ScheduleStoreError::Backend(error) => error,
        _ => invalid(),
    }
}

/// The text stays generic for callers; the log names the rejecting check.
#[track_caller]
fn invalid() -> DbErr {
    let location = std::panic::Location::caller();
    log::warn!(
        "[approval-store] rejected at {}:{}",
        location.file(),
        location.line()
    );
    DbErr::Custom("AI approval delegation is stale or inconsistent".into())
}

fn as_i64(value: u64) -> Result<i64, DbErr> {
    value.try_into().map_err(|_| invalid())
}

fn project(value: &ApprovalDelegation) -> Result<delegation_row::ActiveModel, DbErr> {
    value.validate().map_err(|_| invalid())?;
    Ok(delegation_row::ActiveModel {
        delegation_id: Set(value.delegation_id.clone()),
        conversation_id: Set(value.conversation_id.clone()),
        actor_id: Set(value.owner_id.clone()),
        device_id: Set(value.device_id.clone()),
        state_json: Set(serde_json::to_string(value).map_err(|_| invalid())?),
        version: Set(as_i64(value.ledger_version)?),
        status: Set(value.status.as_str().into()),
        created_at: Set(as_i64(value.created_at_unix_ms)?),
        updated_at: Set(as_i64(value.created_at_unix_ms)?),
        ..Default::default()
    })
}

pub(crate) fn decode(row: &delegation_row::Model) -> Result<ApprovalDelegation, DbErr> {
    let value: ApprovalDelegation = serde_json::from_str(&row.state_json).map_err(|_| invalid())?;
    value.validate().map_err(|_| invalid())?;
    if row.delegation_id != value.delegation_id
        || row.conversation_id != value.conversation_id
        || row.actor_id != value.owner_id
        || row.device_id != value.device_id
        || row.version != as_i64(value.ledger_version)?
        || row.status != value.status.as_str()
        || row.created_at != as_i64(value.created_at_unix_ms)?
    {
        return Err(invalid());
    }
    Ok(value)
}

pub async fn load_active_for_subject(
    db: &DatabaseConnection,
    conversation_id: &str,
    owner_id: &str,
    device_id: &str,
) -> Result<Option<ApprovalDelegation>, DbErr> {
    let read_db = db.read();
    let db = &read_db;
    let session = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(conversation_id))
        .filter(agent_session::Column::ActorId.eq(owner_id.to_owned()))
        .filter(agent_session::Column::DeviceId.eq(device_id))
        .one(db)
        .await?;
    let session = session
        .as_ref()
        .map(|row| PersistedAgentSession::decode_json(&row.state_json).map_err(|_| invalid()))
        .transpose()?;
    if let Some(session) = session.as_ref()
        && !crate::agent_subagent_store::shared_approval_current_on(
            db,
            session,
            jiff::Timestamp::now().as_millisecond(),
        )
        .await?
    {
        return Ok(None);
    }
    let conversation_id = session.as_ref().map_or(conversation_id, |session| {
        session.approval_delegation_conversation_id()
    });
    let row = delegation_row::Entity::find()
        .filter(delegation_row::Column::ConversationId.eq(conversation_id))
        .filter(delegation_row::Column::ActorId.eq(owner_id))
        .filter(delegation_row::Column::DeviceId.eq(device_id))
        .filter(delegation_row::Column::Status.eq("active"))
        .one(db)
        .await?;
    let delegation = row.as_ref().map(decode).transpose()?;
    if delegation
        .as_ref()
        .is_some_and(ApprovalDelegation::is_system_default)
        && !default_reviewer_available(db).await?
    {
        return Ok(None);
    }
    Ok(delegation)
}

/// Restore content-free evidence selection and verify the frozen review digest.
pub(crate) async fn check_permission_target_on<
    C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
>(
    txn: &C,
    session: &PersistedAgentSession,
    request: &desk_diagnose_core::dynamic_run::PermissionRequest,
) -> Result<(), DbErr> {
    use crate::agent_session_store::permission_resume;
    let targetless =
        desk_diagnose_core::permission_grant::permission_device_id(session, request).is_empty();
    if (targetless && !desk_diagnose_core::agent_policy::is_targetless_permission(session, request))
        || !permission_resume::permission_work_current(txn, session, request)
            .await
            .map_err(|_| invalid())?
    {
        return Err(invalid());
    }
    // A central web request has no device to validate.
    if targetless {
        return Ok(());
    }
    permission_resume::validate_permission_device_on(txn, session, request)
        .await
        .map_err(|_| invalid())
}

async fn restore_review_context_on(
    txn: &DatabaseTransaction,
    candidate: &mut desk_diagnose_core::approval_review::ApprovalReviewCandidate,
    session: &PersistedAgentSession,
) -> Result<bool, DbErr> {
    let row = review_row::Entity::find()
        .filter(review_row::Column::CandidateId.eq(&candidate.candidate_id))
        .one(txn)
        .await?;
    let Some(row) = row else { return Ok(false) };
    let authority: desk_diagnose_core::subagent::reservation::ReviewCallAuthority =
        serde_json::from_str(
            row.call_authority_json
                .as_deref()
                .ok_or_else(|| invalid())?,
        )
        .map_err(|_| invalid())?;
    authority
        .context_binding
        .restore(candidate, session)
        .map_err(|_| invalid())?;
    if authority.candidate_id != candidate.candidate_id
        || desk_diagnose_core::approval_review::candidate_sha256(candidate)
            .map_err(|_| invalid())?
            != row.candidate_sha256
    {
        return Err(invalid());
    }
    Ok(true)
}

/// Assemble pending items from current durable state; resume claimed items
/// using their original evidence selection. Every commit checks current authority.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_permission_review_batch(
    db: &DatabaseConnection,
    conversation_id: &str,
    owner_id: &str,
    device_id: &str,
    request_id: &str,
    kind: PendingRequestKind,
    registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
    surface: desk_agent_protocol::capability_provider::ProductSurface,
    readiness_revision: u64,
    now_unix_ms: u64,
) -> Result<Vec<desk_diagnose_core::approval_review::ApprovalReviewCandidate>, DbErr> {
    use desk_diagnose_core::approval_review::{
        PermissionReviewInput, permission_review_base, permission_review_input_kind,
        trusted_permission_descriptor,
    };
    let central = kind == PendingRequestKind::Goal || kind.is_turn_proposal();
    if (!central && readiness_revision == 0) || now_unix_ms == 0 {
        return Err(invalid());
    }
    let txn = db.begin().await?;
    let (session_row, session) = session_on(&txn, conversation_id, owner_id, device_id).await?;
    let in_turn = kind == PendingRequestKind::Directory || kind.is_turn_proposal();
    if (!in_turn && session.turn_state.is_active())
        || !crate::agent_subagent_store::shared_approval_current_on(
            &txn,
            &session,
            as_i64(now_unix_ms)?,
        )
        .await?
    {
        return Err(invalid());
    }
    let delegation_row = delegation_row::Entity::find()
        .filter(
            delegation_row::Column::ConversationId
                .eq(session.approval_delegation_conversation_id()),
        )
        .filter(delegation_row::Column::ActorId.eq(owner_id))
        .filter(delegation_row::Column::DeviceId.eq(device_id))
        .filter(delegation_row::Column::Status.eq("active"))
        .one(&txn)
        .await?
        .ok_or_else(|| invalid())?;
    let delegation = decode(&delegation_row)?;
    let configured = crate::approval_model_provider::load(&txn).await?;
    let budget = usize::try_from(
        configured
            .gateway
            .max_context_tokens
            .ok_or_else(|| invalid())?,
    )
    .map_err(|_| invalid())?;
    let goal_row = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::ActorId.eq(owner_id))
        .filter(goal_row::Column::DeviceId.eq(device_id))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(&txn)
        .await?;
    let goal = goal_row
        .as_ref()
        .map(crate::agent_goal_store::decode)
        .transpose()?;
    if kind == PendingRequestKind::Goal
        && session_row
            .lease_deadline
            .is_some_and(|deadline| deadline.timestamp_millis() > now_unix_ms as i64)
    {
        return Err(invalid());
    }
    if kind == PendingRequestKind::Goal {
        let (request, policy) = goal_review_input_on(&txn, &session, request_id).await?;
        let mut candidate = desk_diagnose_core::goal_review::candidate(
            &session,
            &request,
            &policy,
            &delegation,
            goal.as_ref(),
            now_unix_ms,
        )
        .map_err(|_| invalid())?;
        if !restore_review_context_on(&txn, &mut candidate, &session).await? {
            desk_diagnose_core::approval_review::fit_review_context(
                &mut candidate,
                &session,
                budget,
            )
            .map_err(|_| invalid())?;
        }
        txn.commit().await?;
        return Ok(vec![candidate]);
    }
    if let Some(reference) = kind.proposal_ref(request_id) {
        let proposal = crate::schedule_store::review_proposal_on(&txn, &session, &reference)
            .await
            .map_err(schedule_error)?
            .ok_or_else(invalid)?;
        let mut candidate = proposal
            .candidate(&session, &delegation, now_unix_ms)
            .map_err(|_| invalid())?;
        if !restore_review_context_on(&txn, &mut candidate, &session).await? {
            desk_diagnose_core::approval_review::fit_review_context(
                &mut candidate,
                &session,
                budget,
            )
            .map_err(|_| invalid())?;
        }
        txn.commit().await?;
        return Ok(vec![candidate]);
    }
    if kind == PendingRequestKind::Directory {
        let mut candidate = desk_diagnose_core::directory_review::candidate(
            &session,
            request_id,
            &delegation,
            goal.as_ref(),
            now_unix_ms,
        )
        .map_err(|_| invalid())?;
        if !restore_review_context_on(&txn, &mut candidate, &session).await? {
            desk_diagnose_core::approval_review::fit_review_context(
                &mut candidate,
                &session,
                budget,
            )
            .map_err(|_| invalid())?;
        }
        txn.commit().await?;
        return Ok(vec![candidate]);
    }
    let request = session
        .permission_requests
        .iter()
        .find(|request| request.request_id == request_id)
        .ok_or_else(|| invalid())?;
    check_permission_target_on(&txn, &session, request).await?;
    // An interactive command needs the owner's live terminal at approval time,
    // so AI auto-approval never decides it; the request stays with the owner.
    if desk_diagnose_core::approval_review::requires_owner_decision(request) {
        txn.commit().await?;
        return Ok(Vec::new());
    }
    let authority =
        permission_authority_on(&txn, &session, request_id, readiness_revision, now_unix_ms)
            .await?;
    let mut candidates = Vec::with_capacity(request.items.len());
    for item in &request.items {
        let (descriptor_json, risk) =
            trusted_permission_descriptor(registry, item, surface).map_err(|_| invalid())?;
        let input_kind = permission_review_input_kind(item).map_err(|_| invalid())?;
        let mut candidate = permission_review_base(PermissionReviewInput {
            session: &session,
            request,
            item_id: &item.item_id,
            delegation: &delegation,
            goal: goal.as_ref(),
            descriptor_json: &descriptor_json,
            risk,
            input_kind,
            current_authority: authority.clone(),
            now_unix_ms,
        })
        .map_err(|_| invalid())?;
        if !restore_review_context_on(&txn, &mut candidate, &session).await? {
            desk_diagnose_core::approval_review::prepare_new_permission(
                &mut candidate,
                &session,
                now_unix_ms,
                goal.as_ref(),
            )
            .map_err(|_| invalid())?;
            // A command using owner secrets quotes the records that entered
            // them; when one is gone the owner decides the request.
            let refs = desk_diagnose_core::approval_review::action_secret_refs(&candidate);
            if !refs.is_empty() {
                let refs: Vec<&str> = refs.iter().map(String::as_str).collect();
                let Some(records) =
                    crate::agent_secrets::source_records_on(&txn, &session, &refs).await?
                else {
                    txn.commit().await?;
                    return Ok(Vec::new());
                };
                desk_diagnose_core::approval_review::attach_secret_sources(
                    &mut candidate,
                    &records,
                )
                .map_err(|_| invalid())?;
            }
            desk_diagnose_core::approval_review::fit_review_context(
                &mut candidate,
                &session,
                budget,
            )
            .map_err(|_| invalid())?;
        }
        candidates.push(candidate);
    }
    txn.commit().await?;
    Ok(candidates)
}

pub async fn load_latest_for_subject(
    db: &DatabaseConnection,
    conversation_id: &str,
    owner_id: &str,
    device_id: &str,
) -> Result<Option<ApprovalDelegation>, DbErr> {
    let read_db = db.read();
    let db = &read_db;
    let session = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(conversation_id))
        .filter(agent_session::Column::ActorId.eq(owner_id.to_owned()))
        .filter(agent_session::Column::DeviceId.eq(device_id))
        .one(db)
        .await?;
    let session = session
        .as_ref()
        .map(|row| PersistedAgentSession::decode_json(&row.state_json).map_err(|_| invalid()))
        .transpose()?;
    if let Some(session) = session
        .as_ref()
        .filter(|session| !session.agent_role.is_main())
        && !crate::agent_subagent_store::shared_approval_current_on(
            db,
            session,
            jiff::Timestamp::now().as_millisecond(),
        )
        .await?
    {
        return Ok(None);
    }
    let conversation_id = session.as_ref().map_or(conversation_id, |session| {
        session.approval_delegation_conversation_id()
    });
    let row = delegation_row::Entity::find()
        .filter(delegation_row::Column::ConversationId.eq(conversation_id))
        .filter(delegation_row::Column::ActorId.eq(owner_id))
        .filter(delegation_row::Column::DeviceId.eq(device_id))
        .order_by_desc(delegation_row::Column::CreatedAt)
        .order_by_desc(delegation_row::Column::Id)
        .one(db)
        .await?;
    let delegation = row.as_ref().map(decode).transpose()?;
    if let Some(active) = delegation
        .as_ref()
        .filter(|value| value.status == ApprovalDelegationStatus::Active)
    {
        if let Some(session) = session
            .as_ref()
            .filter(|session| session.agent_role.is_main())
            && !review_mode_current_on(db, session).await?
        {
            return Ok(None);
        }
        if active.is_system_default() && !default_reviewer_available(db).await? {
            return Ok(None);
        }
    }
    Ok(delegation)
}

async fn session_on(
    txn: &DatabaseTransaction,
    conversation_id: &str,
    owner_id: &str,
    device_id: &str,
) -> Result<(agent_session::Model, Box<PersistedAgentSession>), DbErr> {
    let row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(conversation_id))
        .filter(agent_session::Column::ActorId.eq(owner_id))
        .filter(agent_session::Column::DeviceId.eq(device_id))
        .one(txn)
        .await?
        .ok_or_else(|| invalid())?;
    let mut session =
        PersistedAgentSession::decode_boxed_json(&row.state_json).map_err(|_| invalid())?;
    if session.conversation_id != conversation_id
        || session.actor_id != owner_id
        || session.device_id != device_id
        || session.surface != AgentSessionSurface::AiAgent
        || row.version < 0
    {
        return Err(invalid());
    }
    session.version = row.version;
    Ok((row, session))
}

async fn append_audit_on(
    txn: &DatabaseTransaction,
    row: &agent_session::Model,
    session: &mut PersistedAgentSession,
    delegation: &ApprovalDelegation,
    kind: AgentRunEventKind,
    operation_authority: ApprovalDelegationAuthority,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), DbErr> {
    session.last_event_seq = session
        .last_event_seq
        .checked_add(1)
        .ok_or_else(|| invalid())?;
    session.version = row.version.checked_add(1).ok_or_else(|| invalid())?;
    session.updated_at = now.to_rfc3339();
    let event = ApprovalDelegationAuditEvent {
        schema_version: APPROVAL_DELEGATION_AUDIT_SCHEMA_VERSION,
        event: AgentRunEvent {
            schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
            event_id: format!("{}-{}", delegation.delegation_id, kind.as_str()),
            run_id: delegation.conversation_id.clone(),
            event_seq: session.last_event_seq,
            input_revision: session.input_revision,
            kind,
            correlation_id: Some(delegation.delegation_id.clone()),
            source_envelope_ids: vec![],
            result_envelope_ids: vec![],
            created_at: session.updated_at.clone(),
        },
        delegation_id: delegation.delegation_id.clone(),
        operation_authority,
        delegation_revision: delegation.revision,
        status: delegation.status,
    };
    event.validate_for(delegation).map_err(|_| invalid())?;
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(session);
    let changed = crate::agent_session_store::apply_projection_to_update(
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::StateJson,
                Expr::value(session.encode_json_for_storage().map_err(|_| invalid())?),
            )
            .col_expr(agent_session::Column::Version, Expr::value(session.version))
            .col_expr(agent_session::Column::UpdatedAt, Expr::value(now))
            .filter(agent_session::Column::Id.eq(row.id))
            .filter(agent_session::Column::Version.eq(row.version))
            .filter(agent_session::Column::LeaseToken.eq(row.lease_token)),
        &projection,
    )
    .exec(txn)
    .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    agent_run_event::ActiveModel {
        event_id: Set(event.event.event_id.clone()),
        run_id: Set(event.event.run_id.clone()),
        event_seq: Set(as_i64(event.event.event_seq)?),
        input_revision: Set(as_i64(event.event.input_revision)?),
        kind: Set(event.event.kind.as_str().into()),
        correlation_id: Set(event.event.correlation_id.clone()),
        input_seq: Set(None),
        actor_id: Set(Some(delegation.owner_id.clone())),
        source_envelope_ids_json: Set("[]".into()),
        result_envelope_ids_json: Set("[]".into()),
        payload_json: Set(serde_json::to_string(&event).map_err(|_| invalid())?),
        payload_schema_version: Set(i32::from(event.schema_version)),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(txn)
    .await?;
    Ok(())
}

async fn current_goal_on(
    txn: &DatabaseTransaction,
    conversation_id: &str,
    owner_id: &str,
    device_id: &str,
) -> Result<Option<(String, u64, u64)>, DbErr> {
    let row = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::ActorId.eq(owner_id))
        .filter(goal_row::Column::DeviceId.eq(device_id))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(txn)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let goal = crate::agent_goal_store::decode_boxed(&row)?;
    Ok(Some((
        goal.goal_id,
        goal.goal_revision,
        goal.deadline_unix_ms,
    )))
}

#[allow(clippy::too_many_arguments)]
pub async fn open_for_subject(
    db: &DatabaseConnection,
    conversation_id: &str,
    owner_id: &str,
    device_id: &str,
    expected_input_revision: u64,
    owner_authorization_id: String,
    now_unix_ms: u64,
) -> Result<ApprovalDelegation, DbErr> {
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let (session_row, mut session) = session_on(&txn, conversation_id, owner_id, device_id).await?;
    if !session.agent_role.is_main()
        || session.input_revision != expected_input_revision
        || session.turn_state.is_active()
    {
        return Err(invalid());
    }
    desk_diagnose_core::agent_policy::require_approval_policy(&session).map_err(|_| invalid())?;
    let config = crate::approval_model_provider::load(&txn).await?;
    config.destination_identity().map_err(|_| invalid())?;
    let active = delegation_row::Entity::find()
        .filter(delegation_row::Column::ConversationId.eq(conversation_id))
        .filter(delegation_row::Column::Status.eq("active"))
        .one(&txn)
        .await?;
    if active.is_some() {
        return Err(invalid());
    }
    let delegation = ApprovalDelegation::new_usage_only(
        format!("approval-delegation-{}", uuid::Uuid::new_v4()),
        conversation_id.to_owned(),
        owner_id.to_owned(),
        device_id.to_owned(),
        owner_authorization_id,
        now_unix_ms,
    )
    .map_err(|_| invalid())?;
    project(&delegation)?.insert(&txn).await?;
    let now = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
        i64::try_from(now_unix_ms).map_err(|_| invalid())?,
    )
    .ok_or_else(|| invalid())?;
    append_audit_on(
        &txn,
        &session_row,
        &mut session,
        &delegation,
        AgentRunEventKind::ApprovalDelegationOpened,
        delegation.issued_by.clone(),
        now,
    )
    .await?;
    preference::override_mode_on(&txn, &session_row, AgentApprovalMode::AiReview).await?;
    txn.commit().await?;
    Ok(delegation)
}

pub async fn close_for_subject(
    db: &DatabaseConnection,
    conversation_id: &str,
    owner_id: &str,
    device_id: &str,
    delegation_id: &str,
    owner_decision_id: &str,
    now_unix_ms: u64,
) -> Result<ApprovalDelegation, DbErr> {
    let txn = crate::db::begin_write(db, delegation_row::Entity).await?;
    let (session_row, mut session) = session_on(&txn, conversation_id, owner_id, device_id).await?;
    let row = delegation_row::Entity::find()
        .filter(delegation_row::Column::DelegationId.eq(delegation_id))
        .filter(delegation_row::Column::ConversationId.eq(conversation_id))
        .filter(delegation_row::Column::ActorId.eq(owner_id))
        .filter(delegation_row::Column::DeviceId.eq(device_id))
        .one(&txn)
        .await?
        .ok_or_else(|| invalid())?;
    let mut delegation = decode(&row)?;
    delegation
        .close(ApprovalDelegationStatus::Closed)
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
        .col_expr(delegation_row::Column::Status, Expr::value("closed"))
        .col_expr(
            delegation_row::Column::UpdatedAt,
            Expr::value(as_i64(now_unix_ms)?),
        )
        .filter(delegation_row::Column::Id.eq(row.id))
        .filter(delegation_row::Column::Version.eq(row.version))
        .filter(delegation_row::Column::Status.eq("active"))
        .exec(&txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    let now = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
        i64::try_from(now_unix_ms).map_err(|_| invalid())?,
    )
    .ok_or_else(|| invalid())?;
    append_audit_on(
        &txn,
        &session_row,
        &mut session,
        &delegation,
        AgentRunEventKind::ApprovalDelegationClosed,
        ApprovalDelegationAuthority::OwnerDecision {
            decision_id: owner_decision_id.to_owned(),
        },
        now,
    )
    .await?;
    preference::override_mode_on(&txn, &session_row, AgentApprovalMode::Manual).await?;
    txn.commit().await?;
    Ok(delegation)
}

/// Apply only the still-waiting directory, without issuing any capability grant.
async fn commit_directory_on(
    txn: &DatabaseTransaction,
    row: &review_row::Model,
    status: &str,
    review: Option<&desk_diagnose_core::approval_review::ApprovalReviewDecision>,
    candidate: Option<&desk_diagnose_core::approval_review::ApprovalReviewCandidate>,
    failure_reason: Option<desk_diagnose_core::approval_observation::ReviewReason>,
    now: u64,
) -> Result<(), DbErr> {
    use desk_diagnose_core::directory_review::DirectoryDecision;
    if row.source_kind != "directory_proposal" {
        return Ok(());
    }
    let (session_row, session) =
        session_on(txn, &row.conversation_id, &row.actor_id, &row.device_id).await?;
    if desk_diagnose_core::directory_review::pending(&session, &row.source_id).is_err() {
        return Ok(());
    }
    let authority: desk_diagnose_core::subagent::reservation::ReviewCallAuthority =
        serde_json::from_str(
            row.call_authority_json
                .as_deref()
                .ok_or_else(|| invalid())?,
        )
        .map_err(|_| invalid())?;
    if session.input_revision != authority.input_revision
        || session.control_revision != authority.control_revision
        || Some(session.lease_token) != authority.source_planning_lease_token
        || u64::try_from(session_row.lease_token).ok() != authority.source_planning_lease_token
    {
        return Ok(());
    }
    let approved = status == APPROVAL_REVIEW_STATUS_APPROVED;
    let model_decision =
        approved || status == desk_diagnose_core::approval_review::APPROVAL_REVIEW_STATUS_DENIED;
    let mut ai = None;
    let decision = if model_decision {
        let review = review.ok_or_else(|| invalid())?;
        ai = candidate.map(|candidate| {
            desk_diagnose_core::proposal_review::provenance::AiDecisionReason::from_review(
                review, candidate,
            )
        });
        DirectoryDecision {
            source: PermissionDecisionSource::AutomaticReview {
                failures: vec![],
                delegation_id: row.delegation_id.clone(),
                delegation_revision: authority.delegation_revision,
                reviews: vec![
                    desk_diagnose_core::dynamic_run::AiPermissionDecisionEvidence {
                        model_config_revision: u64::try_from(row.model_config_revision)
                            .map_err(|_| invalid())?,
                        item_id: row.source_id.clone(),
                        candidate_id: row.candidate_id.clone(),
                        candidate_expires_at_unix_ms: u64::try_from(row.expires_at)
                            .map_err(|_| invalid())?,
                        reason_code: review.reason_code.clone(),
                        reason: review.reason.clone(),
                        // Only a denial's reason is shown to the executing model.
                        provenance: ai
                            .as_ref()
                            .filter(|_| !approved)
                            .map(|ai| ai.provenance.clone()),
                    },
                ],
                goal_binding: None,
            },
            reason: review.reason.clone(),
            candidate_id: Some(row.candidate_id.clone()),
        }
    } else {
        let reason = desk_diagnose_core::directory_review::failure_reason(failure_reason);
        DirectoryDecision {
            source: PermissionDecisionSource::SystemDecision {
                reason_code: "directory_review_unavailable".into(),
                reason: reason.into(),
            },
            reason: reason.into(),
            candidate_id: Some(row.candidate_id.clone()),
        }
    };
    save_directory_decision_on(
        txn,
        &session_row,
        &session,
        &row.source_id,
        approved,
        decision,
        ai.as_ref(),
        now,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn save_directory_decision_on(
    txn: &DatabaseTransaction,
    session_row: &agent_session::Model,
    session: &PersistedAgentSession,
    request_id: &str,
    approved: bool,
    decision: desk_diagnose_core::directory_review::DirectoryDecision,
    ai: Option<&desk_diagnose_core::proposal_review::provenance::AiDecisionReason>,
    now: u64,
) -> Result<(), DbErr> {
    use desk_diagnose_core::file_scope::transaction::FILE_SCOPE_EVENT_KIND;
    let (mut next, receipt) = desk_diagnose_core::file_scope::transaction::prepare_ai_decision(
        session, request_id, approved, decision, now,
    )
    .map_err(|_| invalid())?;
    // The paused turn sees the decision and resumes its requirement.
    if desk_diagnose_core::directory_tools::record_paused_decision(
        &mut next, request_id, approved, ai,
    )
    .map_err(|_| invalid())?
    {
        desk_agent_data_store::decision_resume::insert_on(
            txn,
            &next,
            &session_row.device_id,
            desk_diagnose_core::proposal_review::DecisionKind::Directory,
            request_id,
            as_i64(now)?,
        )
        .await
        .map_err(|_| invalid())?;
    }
    let timestamp = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(as_i64(now)?)
        .ok_or_else(|| invalid())?;
    let timestamp = timestamp.max(session_row.updated_at);
    next.updated_at = timestamp.to_rfc3339();
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(&next);
    let changed = crate::agent_session_store::apply_projection_to_update(
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::StateJson,
                Expr::value(next.encode_json_for_storage().map_err(|_| invalid())?),
            )
            .col_expr(agent_session::Column::Version, Expr::value(next.version))
            .col_expr(agent_session::Column::UpdatedAt, Expr::value(timestamp))
            .filter(agent_session::Column::Id.eq(session_row.id))
            .filter(agent_session::Column::Version.eq(session_row.version))
            .filter(agent_session::Column::LeaseToken.eq(session_row.lease_token)),
        &projection,
    )
    .exec(txn)
    .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    agent_run_event::ActiveModel {
        event_id: Set(receipt.event_id.clone()),
        run_id: Set(next.conversation_id.clone()),
        event_seq: Set(as_i64(receipt.event_seq)?),
        input_revision: Set(as_i64(next.input_revision)?),
        kind: Set(FILE_SCOPE_EVENT_KIND.into()),
        actor_id: Set(Some(next.actor_id.clone())),
        correlation_id: Set(Some(receipt.update.client_request_id.clone())),
        input_seq: Set(None),
        source_envelope_ids_json: Set("[]".into()),
        result_envelope_ids_json: Set("[]".into()),
        payload_json: Set(serde_json::to_string(&receipt).map_err(|_| invalid())?),
        payload_schema_version: Set(1),
        created_at: Set(timestamp),
        ..Default::default()
    }
    .insert(txn)
    .await?;
    Ok(())
}

/// End an unreviewable proposal without leaving the running tool waiting forever.
pub async fn deny_directory_unavailable(
    db: &DatabaseConnection,
    conversation: &str,
    owner: &str,
    device: &str,
    request_id: &str,
    now: u64,
    only_expired: bool,
) -> Result<(), DbErr> {
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let (session_row, session) = session_on(&txn, conversation, owner, device).await?;
    if desk_diagnose_core::directory_review::pending(&session, request_id).is_err()
        || !crate::agent_subagent_store::shared_approval_current_on(&txn, &session, as_i64(now)?)
            .await?
    {
        return Ok(());
    }
    let record = desk_diagnose_core::directory_review::pending(&session, request_id)
        .map_err(|_| invalid())?;
    let expired = desk_diagnose_core::directory_review::deadline(record)
        .is_ok_and(|deadline| now >= deadline);
    if only_expired && !expired {
        return Ok(());
    }
    if review_row::Entity::find()
        .filter(review_row::Column::ConversationId.eq(conversation))
        .filter(review_row::Column::DeviceId.eq(device))
        .filter(review_row::Column::SourceKind.eq("directory_proposal"))
        .filter(review_row::Column::SourceId.eq(request_id))
        .filter(
            review_row::Column::Status
                .eq(desk_diagnose_core::approval_review::APPROVAL_REVIEW_STATUS_REVIEWING),
        )
        .one(&txn)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let Some(row) = delegation_row::Entity::find()
        .filter(
            delegation_row::Column::ConversationId
                .eq(session.approval_delegation_conversation_id()),
        )
        .filter(delegation_row::Column::Status.eq("active"))
        .one(&txn)
        .await?
    else {
        return Ok(());
    };
    let delegation = decode(&row)?;
    delegation
        .require_current_for_session(&session)
        .map_err(|_| invalid())?;
    let reason_category = crate::approval_metrics::unavailable_reason_on(&txn).await;
    let reason_category = if expired {
        desk_diagnose_core::approval_observation::ReviewReason::CandidateExpired
    } else {
        reason_category
    };
    let reason = desk_diagnose_core::directory_review::failure_reason(Some(reason_category));
    let decision = desk_diagnose_core::directory_review::DirectoryDecision {
        source: PermissionDecisionSource::SystemDecision {
            reason_code: "directory_review_unavailable".into(),
            reason: reason.into(),
        },
        reason: reason.into(),
        candidate_id: None,
    };
    save_directory_decision_on(
        &txn,
        &session_row,
        &session,
        request_id,
        false,
        decision,
        None,
        now,
    )
    .await?;
    if let Some(identity) = session.agent_role.subagent() {
        desk_agent_data_store::agent_view_clock::bump_on(&txn, &identity.root_conversation_id)
            .await?;
    }
    txn.commit().await?;
    let tracking = desk_diagnose_core::approval_observation::ReviewTracking::queued(
        owner,
        device,
        conversation,
        session.approval_delegation_conversation_id(),
        &delegation.delegation_id,
        delegation.revision,
        "directory_proposal",
        request_id,
        now as i64,
    )
    .settled("unavailable", Some(reason_category), now as i64);
    crate::approval_metrics::submit(
        &tracking,
        desk_diagnose_core::model_observability::ObservationPhase::Terminal,
        0,
        now as i64,
    );
    Ok(())
}

struct CapacityContext {
    delegation: ApprovalDelegation,
    goal: Option<desk_diagnose_core::goal::GoalRun>,
    budget: usize,
}

async fn capacity_context(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
) -> Result<Option<CapacityContext>, desk_agent_protocol::AgentError> {
    let failure = || desk_agent_protocol::AgentError {
        kind: desk_agent_protocol::AgentErrorKind::Internal,
        message: "Approval capacity configuration could not be read".into(),
        retryable: true,
        safe_for_model: true,
        error_code: None,
    };
    let Some(delegation) = load_active_for_subject(
        db,
        &session.conversation_id,
        &session.actor_id,
        &session.device_id,
    )
    .await
    .map_err(|_| failure())?
    else {
        return Ok(None);
    };
    if delegation.status
        != desk_diagnose_core::approval_delegation::ApprovalDelegationStatus::Active
    {
        return Ok(None);
    }
    let configured = crate::approval_model_provider::load(db)
        .await
        .map_err(|_| failure())?;
    let budget = usize::try_from(configured.gateway.max_context_tokens.ok_or_else(failure)?)
        .map_err(|_| failure())?;
    let goal = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(&session.conversation_id))
        .filter(goal_row::Column::ActorId.eq(&session.actor_id))
        .filter(goal_row::Column::DeviceId.eq(&session.device_id))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(db)
        .await
        .map_err(|_| failure())?;
    let goal = goal
        .as_ref()
        .map(crate::agent_goal_store::decode)
        .transpose()
        .map_err(|_| failure())?;
    Ok(Some(CapacityContext {
        delegation,
        goal,
        budget,
    }))
}

pub async fn validate_permission_capacity(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
    request: &desk_diagnose_core::dynamic_run::PermissionRequest,
    registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
) -> Result<(), desk_agent_protocol::AgentError> {
    let Some(context) = capacity_context(db, session).await? else {
        return Ok(());
    };
    desk_diagnose_core::approval_review::preflight_review_capacity(
        session,
        request,
        &context.delegation,
        context.goal.as_ref(),
        registry,
        desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner,
        context.budget,
    )
    .map_err(desk_diagnose_core::approval_review::capacity_error)
}

pub async fn validate_directory_capacity(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
    device_id: &str,
    proposal: desk_diagnose_core::file_scope::DirectoryProposal,
    now_unix_ms: u64,
) -> Result<(), desk_agent_protocol::AgentError> {
    let Some(context) = capacity_context(db, session).await? else {
        return Ok(());
    };
    desk_diagnose_core::directory_review::preflight_capacity(
        session,
        device_id,
        proposal,
        &context.delegation,
        context.goal.as_ref(),
        context.budget,
        now_unix_ms,
    )
    .map_err(desk_diagnose_core::approval_review::capacity_error)
}

async fn goal_review_input_on<C: ConnectionTrait + crate::config::ConfigConnection>(
    txn: &C,
    session: &PersistedAgentSession,
    request_id: &str,
) -> Result<
    (
        desk_diagnose_core::goal::GoalOpenRequest,
        desk_agent_protocol::ai_agent::goal_budget::GoalBudgetPolicy,
    ),
    DbErr,
> {
    use crate::entity::agent_goal_open_request as goal_request;
    let row = goal_request::Entity::find()
        .filter(goal_request::Column::RequestId.eq(request_id))
        .filter(goal_request::Column::ConversationId.eq(&session.conversation_id))
        .filter(goal_request::Column::ActorId.eq(&session.actor_id))
        .filter(goal_request::Column::DeviceId.eq(&session.device_id))
        .one(txn)
        .await?
        .ok_or_else(|| invalid())?;
    Ok((
        crate::agent_goal_open_store::decode(&row)?,
        crate::goal_budget_policy::read(txn).await?,
    ))
}

async fn commit_goal_on(
    txn: &DatabaseTransaction,
    row: &review_row::Model,
    status: &str,
    review: Option<&desk_diagnose_core::approval_review::ApprovalReviewDecision>,
    failure: Option<desk_diagnose_core::approval_observation::ReviewReason>,
    now: u64,
) -> Result<(), DbErr> {
    if row.source_kind != "goal_proposal" {
        return Ok(());
    }
    let (_, session) = session_on(txn, &row.conversation_id, &row.actor_id, &row.device_id).await?;
    let authority: desk_diagnose_core::subagent::reservation::ReviewCallAuthority =
        serde_json::from_str(
            row.call_authority_json
                .as_deref()
                .ok_or_else(|| invalid())?,
        )
        .map_err(|_| invalid())?;
    if session.input_revision != authority.input_revision
        || session.control_revision != authority.control_revision
    {
        return Ok(());
    }
    let Some(delegation_row) = delegation_row::Entity::find()
        .filter(delegation_row::Column::DelegationId.eq(&row.delegation_id))
        .one(txn)
        .await?
    else {
        return Ok(());
    };
    let delegation = decode(&delegation_row)?;
    if delegation.require_current_for_session(&session).is_err()
        || delegation.revision != authority.delegation_revision
    {
        return Ok(());
    }
    let approved = status == APPROVAL_REVIEW_STATUS_APPROVED;
    let (source, reason) = if approved
        || status == desk_diagnose_core::approval_review::APPROVAL_REVIEW_STATUS_DENIED
    {
        let decision = review.ok_or_else(|| invalid())?;
        (
            PermissionDecisionSource::AutomaticReview {
                failures: vec![],
                delegation_id: row.delegation_id.clone(),
                delegation_revision: authority.delegation_revision,
                reviews: vec![
                    desk_diagnose_core::dynamic_run::AiPermissionDecisionEvidence {
                        model_config_revision: row
                            .model_config_revision
                            .try_into()
                            .map_err(|_| invalid())?,
                        item_id: row.source_id.clone(),
                        candidate_id: row.candidate_id.clone(),
                        candidate_expires_at_unix_ms: row
                            .expires_at
                            .try_into()
                            .map_err(|_| invalid())?,
                        reason_code: decision.reason_code.clone(),
                        reason: decision.reason.clone(),
                        // A goal decision answers no permission request, so its
                        // reason is never traced to a requesting output.
                        provenance: None,
                    },
                ],
                goal_binding: None,
            },
            decision.reason.clone(),
        )
    } else {
        let detail = failure
            .map(|value| format!("{value:?}"))
            .unwrap_or_else(|| "Unknown".into());
        let reason = format!(
            "AI goal approval could not finish ({detail}). No goal or device operation was authorized."
        );
        (
            PermissionDecisionSource::SystemDecision {
                reason_code: "goal_review_unavailable".into(),
                reason: reason.clone(),
            },
            reason,
        )
    };
    let decision = desk_diagnose_core::goal_review::GoalReviewDecision {
        candidate_id: row.candidate_id.clone(),
        action_sha256: row.action_sha256.clone(),
        source,
        reason,
    };
    let decided_at = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
        now.try_into().map_err(|_| invalid())?,
    )
    .ok_or_else(|| invalid())?;
    let result = desk_diagnose_core::future::send_phase(|| {
        crate::agent_goal_open_store::decide_on(
            txn,
            &row.conversation_id,
            &row.actor_id,
            &row.device_id,
            &row.source_id,
            approved,
            decided_at,
            Some(decision),
        )
    })
    .await?;
    if approved && result.is_none() {
        return Err(invalid());
    }
    Ok(())
}

pub async fn deny_goal_unavailable(
    db: &DatabaseConnection,
    conversation: &str,
    owner: &str,
    device: &str,
    request_id: &str,
    now: u64,
    reason_category: desk_diagnose_core::approval_observation::ReviewReason,
) -> Result<bool, DbErr> {
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let (_, session) = session_on(&txn, conversation, owner, device).await?;
    let Some(row) = delegation_row::Entity::find()
        .filter(delegation_row::Column::ConversationId.eq(conversation))
        .filter(delegation_row::Column::Status.eq("active"))
        .one(&txn)
        .await?
    else {
        return Ok(false);
    };
    let delegation = decode(&row)?;
    if delegation.require_current_for_session(&session).is_err() {
        return Ok(false);
    }
    if review_row::Entity::find()
        .filter(review_row::Column::ConversationId.eq(conversation))
        .filter(review_row::Column::SourceKind.eq("goal_proposal"))
        .filter(review_row::Column::SourceId.eq(request_id))
        .filter(
            review_row::Column::Status
                .eq(desk_diagnose_core::approval_review::APPROVAL_REVIEW_STATUS_REVIEWING),
        )
        .one(&txn)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    let (request, policy) = goal_review_input_on(&txn, &session, request_id).await?;
    let action = desk_diagnose_core::goal_review::action(&session, &request, &policy)
        .map_err(|_| invalid())?;
    use sha2::{Digest, Sha256};
    let action_sha256 = format!("{:x}", Sha256::digest(action.as_bytes()));
    let source = desk_diagnose_core::approval_review::ApprovalSource::GoalProposal {
        request_id: request_id.into(),
    };
    let candidate_id = desk_diagnose_core::approval_review::source_review_candidate_id(
        &delegation.delegation_id,
        delegation.revision,
        &source,
        &action_sha256,
    )
    .map_err(|_| invalid())?;
    let reason = desk_diagnose_core::goal_review::failure_reason(reason_category);
    let decision = desk_diagnose_core::goal_review::GoalReviewDecision {
        candidate_id,
        action_sha256,
        source: PermissionDecisionSource::SystemDecision {
            reason_code: desk_diagnose_core::goal_review::failure_code(reason_category).into(),
            reason: reason.clone(),
        },
        reason,
    };
    let result = crate::agent_goal_open_store::decide_on(
        &txn,
        conversation,
        owner,
        device,
        request_id,
        false,
        sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
            now.try_into().map_err(|_| invalid())?,
        )
        .ok_or_else(|| invalid())?,
        Some(decision),
    )
    .await?;
    txn.commit().await?;
    if let Some((request, _)) = &result {
        desk_diagnose_core::model_observability::permission::goal_open_closed(
            request,
            now as i64,
            crate::model_metrics::runtime::submit,
        );
        let tracking = desk_diagnose_core::approval_observation::ReviewTracking::queued(
            owner,
            device,
            conversation,
            conversation,
            &delegation.delegation_id,
            delegation.revision,
            "goal_proposal",
            request_id,
            now as i64,
        )
        .settled("unavailable", Some(reason_category), now as i64);
        crate::approval_metrics::submit(
            &tracking,
            desk_diagnose_core::model_observability::ObservationPhase::Terminal,
            0,
            now as i64,
        );
    }
    Ok(result.is_some())
}

/// Recheck the goal source inside the reviewer dispatch transaction.
pub(crate) async fn validate_goal_source_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request_id: &str,
    action_sha256: &str,
    now: u64,
) -> Result<(), DbErr> {
    let (request, policy) = goal_review_input_on(txn, session, request_id).await?;
    let goal = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(&session.conversation_id))
        .filter(goal_row::Column::ActorId.eq(&session.actor_id))
        .filter(goal_row::Column::DeviceId.eq(&session.device_id))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(txn)
        .await?
        .as_ref()
        .map(crate::agent_goal_store::decode)
        .transpose()?;
    desk_diagnose_core::goal_review::pending(session, &request, goal.as_ref(), now)
        .map_err(|_| invalid())?;
    let action = desk_diagnose_core::goal_review::action(session, &request, &policy)
        .map_err(|_| invalid())?;
    use sha2::{Digest, Sha256};
    if format!("{:x}", Sha256::digest(action.as_bytes())) != action_sha256
        || !request
            .model_binding
            .follows(&crate::agent_goal_open_store::current_model_binding_on(txn, &request).await?)
    {
        return Err(invalid());
    }
    Ok(())
}

/// Pending requests whose automatic review settled as `unavailable` for a
/// reviewer failure (rather than a policy/expiry block) wait for the owner.
pub(crate) async fn handed_off_permission_request_ids_on<C: ConnectionTrait>(
    db: &C,
    conversation_id: &str,
    actor_id: &str,
    device_id: &str,
    requests: &[desk_diagnose_core::dynamic_run::PermissionRequest],
) -> Result<std::collections::HashSet<String>, DbErr> {
    use desk_diagnose_core::dynamic_run::PermissionRequestState;
    let mut source_to_request = std::collections::HashMap::new();
    for request in requests {
        if request.state != PermissionRequestState::Pending {
            continue;
        }
        for item in &request.items {
            if let Ok(source_id) = permission_review_source_id(&request.request_id, &item.item_id) {
                source_to_request.insert(source_id, request.request_id.as_str());
            }
        }
    }
    if source_to_request.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let source_ids: Vec<&str> = source_to_request.keys().map(String::as_str).collect();
    let mut handed_off = std::collections::HashSet::new();
    for chunk in source_ids.chunks(256) {
        let rows = review_row::Entity::find()
            .filter(review_row::Column::ConversationId.eq(conversation_id))
            .filter(review_row::Column::ActorId.eq(actor_id))
            .filter(review_row::Column::DeviceId.eq(device_id))
            .filter(review_row::Column::SourceKind.eq(APPROVAL_REVIEW_SOURCE_PERMISSION_ITEM))
            .filter(
                review_row::Column::Status
                    .eq(desk_diagnose_core::approval_review::APPROVAL_REVIEW_STATUS_UNAVAILABLE),
            )
            .filter(review_row::Column::SourceId.is_in(chunk.iter().copied()))
            .all(db)
            .await?;
        for row in rows {
            if desk_diagnose_core::approval_review::review_hands_off_to_owner(
                &row.status,
                row.statistics_json.as_deref(),
            ) && let Some(request_id) = source_to_request.get(&row.source_id)
            {
                handed_off.insert((*request_id).to_owned());
            }
        }
    }
    Ok(handed_off)
}

pub(crate) async fn permission_batch_hands_off_to_owner(
    db: &DatabaseConnection,
    conversation_id: &str,
    actor_id: &str,
    device_id: &str,
    candidates: &[desk_diagnose_core::approval_review::ApprovalReviewCandidate],
) -> Result<bool, DbErr> {
    if candidates.is_empty() {
        return Ok(false);
    }
    let candidate_ids: Vec<&str> = candidates
        .iter()
        .map(|candidate| candidate.candidate_id.as_str())
        .collect();
    for chunk in candidate_ids.chunks(256) {
        let rows = review_row::Entity::find()
            .filter(review_row::Column::ConversationId.eq(conversation_id))
            .filter(review_row::Column::ActorId.eq(actor_id))
            .filter(review_row::Column::DeviceId.eq(device_id))
            .filter(review_row::Column::SourceKind.eq(APPROVAL_REVIEW_SOURCE_PERMISSION_ITEM))
            .filter(
                review_row::Column::Status
                    .eq(desk_diagnose_core::approval_review::APPROVAL_REVIEW_STATUS_UNAVAILABLE),
            )
            .filter(review_row::Column::CandidateId.is_in(chunk.iter().copied()))
            .all(db)
            .await?;
        if rows.iter().any(|row| {
            desk_diagnose_core::approval_review::review_hands_off_to_owner(
                &row.status,
                row.statistics_json.as_deref(),
            )
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
#[tokio::test]
async fn denial_keys_never_combine_independent_items_or_count_unavailable_reviewers() {
    use desk_agent_data_store::entity_table::EntityTableExt;
    use desk_diagnose_core::approval_review::denial::DenialKeys;
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    let schema = sea_orm::Schema::new(db.get_database_backend());
    db.execute(&schema.entity_table(review_row::Entity))
        .await
        .unwrap();
    let txn = db.begin().await.unwrap();
    let keys = DenialKeys {
        reviewed: "ab".into(),
        steps: vec!["a".into(), "b".into()],
    };
    for (index, (key, status)) in [
        ("a", "denied"),
        ("b", "denied"),
        ("a", "denied"),
        ("a", "unavailable"),
        ("a", "approved"),
        ("ab", "denied"),
        ("a", "denied"),
    ]
    .into_iter()
    .enumerate()
    {
        review_row::ActiveModel {
            candidate_id: Set(format!("prior-{index}")),
            conversation_id: Set("conversation".into()),
            actor_id: Set("owner".into()),
            device_id: Set("11".into()),
            delegation_id: Set("delegation".into()),
            model_config_revision: Set(1),
            source_kind: Set("permission_item".into()),
            source_id: Set(format!("item-{index}")),
            denial_key: Set(Some(key.to_owned())),
            action_sha256: Set("action".into()),
            candidate_sha256: Set("candidate".into()),
            status: Set(status.to_string()),
            lease_epoch: Set(1),
            reserved_tokens: Set(1),

            expires_at: Set(100),
            created_at: Set(1),
            updated_at: Set(1),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .unwrap();

        assert_eq!(review_limit_reached(&txn, &keys).await.unwrap(), index == 6);
    }
    let other = DenialKeys {
        reviewed: "b".into(),
        steps: vec![],
    };
    assert!(!review_limit_reached(&txn, &other).await.unwrap());
}
