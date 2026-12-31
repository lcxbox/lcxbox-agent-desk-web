//! Single-instance durable permission continuation claims and maintenance.
use super::*;
use crate::config::connection::DatabaseTransaction;
use crate::entity::agent_permission_resume as resume;
use desk_diagnose_core::{
    dynamic_run::{PermissionDecidedEvent, PermissionRequest},
    session::TriggerOrigin,
};
use sea_orm::ConnectionTrait;

#[derive(Clone)]
pub(super) struct ClaimBinding {
    request_id: String,
    expected_version: i64,
    grants: Vec<desk_agent_protocol::capability_grant::CapabilityGrant>,
}

fn invalid() -> AgentError {
    internal("Original permission continuation is inconsistent")
}
fn storage(_: sea_orm::DbErr) -> AgentError {
    transport("Permission continuation storage is unavailable; retry")
}

pub fn turn_id(run_id: &str, request_id: &str) -> String {
    desk_diagnose_core::schedule::permission_wait::resume_turn_id(run_id, request_id)
}

pub(super) async fn insert_pending(
    db: &DatabaseTransaction,
    session: &PersistedAgentSession,
    event: &PermissionDecidedEvent,
) -> Result<(), AgentError> {
    resume::ActiveModel {
        permission_id: Set(turn_id(&session.conversation_id, &event.request_id)),
        decision_event_id: Set(event.event.event_id.clone()),
        run_id: Set(session.conversation_id.clone()),
        request_id: Set(event.request_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        input_revision: Set(i64::try_from(event.request_input_revision).map_err(|_| invalid())?),
        state: Set("pending".into()),
        turn_id: Set(None),
        version: Set(1),
        created_at: Set(now_from(&event.event.created_at)),
        updated_at: Set(now_from(&event.event.created_at)),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(storage)?;
    Ok(())
}

async fn record(
    db: &impl ConnectionTrait,
    session: &PersistedAgentSession,
    request_id: &str,
) -> Result<(resume::Model, PermissionDecidedEvent), AgentError> {
    let row = resume::Entity::find()
        .filter(resume::Column::PermissionId.eq(turn_id(&session.conversation_id, request_id)))
        .one(db)
        .await
        .map_err(storage)?
        .ok_or_else(invalid)?;
    let decision = permission_receipt::decided_on(db, session, request_id)
        .await?
        .ok_or_else(invalid)?;
    if row.run_id != session.conversation_id
        || row.request_id != request_id
        || row.actor_id != session.actor_id
        || row.device_id != session.device_id
        || row.decision_event_id != decision.event.event_id
        || row.input_revision
            != i64::try_from(decision.request_input_revision).map_err(|_| invalid())?
        || row.created_at
            != desk_utils::datetime::parse_rfc3339(&decision.event.created_at)
                .map(desk_agent_data_store::datetime::to_database)
                .map_err(|_| invalid())?
        || row.version < 1
        || !match (row.state.as_str(), row.turn_id.as_deref()) {
            ("pending" | "superseded" | "goal_handled" | "failed", None) => true,
            ("started" | "settled", Some(id)) => {
                id == row.permission_id
                    || (session.trigger_origin == TriggerOrigin::ScheduledTask
                        && id == format!("{}-turn", session.conversation_id))
            }
            _ => false,
        }
    {
        return Err(invalid());
    }
    Ok((row, decision))
}

async fn transition(
    db: &DatabaseTransaction,
    row: &resume::Model,
    state: &str,
    started: bool,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), AgentError> {
    let result = resume::Entity::update_many()
        .col_expr(resume::Column::State, Expr::value(state))
        .col_expr(
            resume::Column::TurnId,
            Expr::value(started.then(|| row.permission_id.clone())),
        )
        .col_expr(
            resume::Column::Version,
            Expr::value(row.version.checked_add(1).ok_or_else(invalid)?),
        )
        .col_expr(resume::Column::UpdatedAt, Expr::value(now))
        .filter(resume::Column::Id.eq(row.id))
        .filter(resume::Column::Version.eq(row.version))
        .filter(resume::Column::State.eq(&row.state))
        .exec(db)
        .await
        .map_err(storage)?;
    if result.rows_affected != 1 {
        return Err(transport("Permission continuation claim conflicted"));
    }
    Ok(())
}

/// Move the pending resume rows of the other requests of `request_id`'s
/// approval group to `superseded`. Returns false when one of their decisions
/// no longer belongs to the session's current input.
pub(crate) async fn supersede_group_rows_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request_id: &str,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<bool, AgentError> {
    for member in group_members(session, request_id) {
        if let Some(decision) =
            permission_receipt::decided_on(txn, session, &member.request_id).await?
            && decision.request_input_revision != session.input_revision
        {
            return Ok(false);
        }
        let row = resume::Entity::find()
            .filter(
                resume::Column::PermissionId
                    .eq(turn_id(&session.conversation_id, &member.request_id)),
            )
            .one(txn)
            .await
            .map_err(storage)?;
        if let Some(row) = row.filter(|row| row.state == "pending") {
            transition(txn, &row, "superseded", false, now).await?;
        }
    }
    Ok(true)
}

/// The other requests of the approval group `request_id` belongs to.
pub(crate) fn group_members<'a>(
    session: &'a PersistedAgentSession,
    request_id: &str,
) -> Vec<&'a PermissionRequest> {
    let Some(group_id) = session
        .permission_requests
        .iter()
        .find(|request| request.request_id == request_id)
        .and_then(|request| request.group.as_ref())
        .map(|group| group.group_id.as_str())
    else {
        return Vec::new();
    };
    session
        .permission_requests
        .iter()
        .filter(|request| {
            request.request_id != request_id
                && request
                    .group
                    .as_ref()
                    .is_some_and(|group| group.group_id == group_id)
        })
        .collect()
}

fn current_decision<'a>(
    session: &'a PersistedAgentSession,
    decision: &PermissionDecidedEvent,
) -> Result<&'a PermissionRequest, AgentError> {
    session
        .permission_requests
        .iter()
        .find(|request| {
            request.request_id == decision.request_id
                && request.input_revision == decision.request_input_revision
                && request.state == decision.resulting_state
        })
        .ok_or_else(invalid)
}

pub(crate) async fn validate_permission_device_on<
    C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
>(
    txn: &C,
    session: &PersistedAgentSession,
    request: &PermissionRequest,
) -> Result<(), AgentError> {
    if !permission_device_current_on(txn, session, request).await? {
        return Err(invalid());
    }
    Ok(())
}

/// Whether the request's target device is still on the roster and admitted.
/// `Err` is a storage failure only.
pub(crate) async fn permission_device_current_on<
    C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
>(
    txn: &C,
    session: &PersistedAgentSession,
    request: &PermissionRequest,
) -> Result<bool, AgentError> {
    if !permission_roster_current(txn, session, request).await? {
        return Ok(false);
    }
    if session.device_id.is_empty()
        && let Some(device_id) = request.selected_device_id()
        && (!session.admits_agent_device(device_id)
            || crate::agent_run_event_store::eligible_request_device_ids(
                txn,
                &[device_id.to_owned()],
            )
            .await?
            .is_empty())
    {
        return Ok(false);
    }
    Ok(true)
}

pub(crate) async fn permission_work_current<
    C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
>(
    txn: &C,
    session: &PersistedAgentSession,
    request: &PermissionRequest,
) -> Result<bool, AgentError> {
    match crate::issue_connections::check_work_on(
        txn,
        session,
        request.selected_device_id().is_some() || !session.device_id.is_empty(),
        jiff::Timestamp::now().as_millisecond(),
    )
    .await
    {
        Ok(()) => {}
        Err(desk_agent_data_store::AgentStoreError::Inaccessible) => return Ok(false),
        Err(error) => return Err(error.into_agent_error()),
    }
    Ok(true)
}

async fn permission_roster_current<C: sea_orm::ConnectionTrait>(
    txn: &C,
    session: &PersistedAgentSession,
    request: &PermissionRequest,
) -> Result<bool, AgentError> {
    let Some(device_id) = request.selected_device_id() else {
        return Ok(true);
    };
    desk_agent_data_store::device_roster::permits_current_target(txn, session, device_id)
        .await
        .map_err(|error| error.into_agent_error())
}

async fn validate_permission_target_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request: &PermissionRequest,
) -> Result<(), AgentError> {
    if session.device_id.is_empty()
        && let Some(device_id) = request.selected_device_id()
        && (!session.admits_agent_device(device_id)
            || crate::agent_run_event_store::eligible_request_device_ids(
                txn,
                &[device_id.to_owned()],
            )
            .await?
            .is_empty())
    {
        return Err(invalid());
    }
    Ok(())
}

impl SignalAgentSessionStore {
    /// Read a scheduled decision and its grants coherently without recovering
    /// or claiming either lease. The occurrence claim rechecks this snapshot.
    pub(crate) async fn pending_scheduled_permission(
        &self,
        run_id: &str,
        request_id: &str,
        device_id: &str,
    ) -> Result<
        Option<(
            PersistedAgentSession,
            Vec<desk_agent_protocol::capability_grant::CapabilityGrant>,
        )>,
        AgentError,
    > {
        let txn = self.db.begin().await.map_err(storage)?;
        let row = find(&txn, run_id)
            .await
            .map_err(storage)?
            .ok_or_else(invalid)?;
        let session = permission_receipt::session(
            &row,
            run_id,
            &crate::control_authorizer::SINGLE_ACCOUNT_USER_ID.to_string(),
            device_id,
        )?;
        if session.trigger_origin != TriggerOrigin::ScheduledContinuation
            || session.turn_state.is_active()
        {
            return Ok(None);
        }
        let (receipt, decision) = record(&txn, &session, request_id).await?;
        if receipt.state != "pending" || session.input_revision != decision.request_input_revision {
            return Ok(None);
        }
        current_decision(&session, &decision)?;
        desk_diagnose_core::agent_policy::require_current_policy(session.policy_revision)?;
        let grants =
            crate::capability_grant_store::SignalCapabilityGrantStore::list_for_session_on(
                &txn,
                run_id,
                &session.actor_id,
                device_id,
            )
            .await
            .map_err(storage)?;
        txn.commit().await.map_err(storage)?;
        Ok(Some((*session, grants)))
    }

    pub fn with_permission_resume(
        mut self,
        request_id: String,
        expected_version: i64,
        grants: Vec<desk_agent_protocol::capability_grant::CapabilityGrant>,
    ) -> Self {
        self.permission_resume = Some(ClaimBinding {
            request_id,
            expected_version,
            grants,
        });
        self
    }

    pub async fn permission_resume_candidates(
        &self,
        after_id: i64,
        limit: u64,
    ) -> Result<Vec<resume::Model>, AgentError> {
        if after_id < 0 || limit == 0 || limit > 256 {
            return Err(invalid());
        }
        resume::Entity::find()
            .filter(resume::Column::Id.gt(after_id))
            .filter(resume::Column::State.is_in(["pending", "started"]))
            .order_by_asc(resume::Column::Id)
            .limit(limit)
            .all(&self.db.read())
            .await
            .map_err(storage)
    }

    /// Scan rows are hints only. Recheck identity before recovering an original
    /// lease, then read the decision and session together in a fresh transaction.
    pub async fn pending_permission_resume(
        &self,
        candidate: &resume::Model,
        now: sea_orm::prelude::DateTimeUtc,
    ) -> Result<Option<PersistedAgentSession>, AgentError> {
        let row = find(&self.db, &candidate.run_id)
            .await
            .map_err(storage)?
            .ok_or_else(invalid)?;
        let session = permission_receipt::session(
            &row,
            &candidate.run_id,
            &candidate.actor_id,
            &candidate.device_id,
        )?;
        // Only the scheduled executor may pair this session with its occurrence.
        if matches!(
            session.trigger_origin,
            TriggerOrigin::ScheduledContinuation | TriggerOrigin::ScheduledTask
        ) {
            return Ok(None);
        }
        let (original, _) = record(&self.db, &session, &candidate.request_id).await?;
        if original.id != candidate.id || original.permission_id != candidate.permission_id {
            return Err(invalid());
        }
        if (original.state == "started" && session.current_turn_id == original.turn_id)
            || (original.state == "pending"
                && i64::try_from(session.input_revision).ok() == Some(original.input_revision))
        {
            self.settle_lapsed_session(&row, now).await?;
        }
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity)
            .await
            .map_err(storage)?;
        let row = find(&txn, &candidate.run_id)
            .await
            .map_err(storage)?
            .ok_or_else(invalid)?;
        let mut session = permission_receipt::session(
            &row,
            &candidate.run_id,
            &candidate.actor_id,
            &candidate.device_id,
        )?;
        // Only the scheduled executor may pair this session with its occurrence.
        if matches!(
            session.trigger_origin,
            TriggerOrigin::ScheduledContinuation | TriggerOrigin::ScheduledTask
        ) {
            return Ok(None);
        }
        let (resume, decision) = record(&txn, &session, &candidate.request_id).await?;
        if resume.state == "started" {
            if session.current_turn_id.as_deref() != resume.turn_id.as_deref()
                || !session.turn_state.is_active()
            {
                transition(&txn, &resume, "settled", true, now).await?;
            }
            txn.commit().await.map_err(storage)?;
            return Ok(None);
        }
        if resume.state != "pending" {
            return Ok(None);
        }
        if session.desktop.as_ref().is_some_and(|d| {
            !crate::desktop_assistance::global_desktop_assistance()
                .valid_action(&session.device_id, &d.binding(&session.conversation_id))
        }) && session.input_revision == decision.request_input_revision
        {
            crate::desktop_assistance::close_desktop_wait(&txn, &row, &mut session)
                .await
                .map_err(|e| e.into_agent_error())?;
            txn.commit().await.map_err(storage)?;
            return Ok(None);
        }
        if (session.device_id.is_empty() && session.main_stopped)
            || session.input_revision != decision.request_input_revision
        {
            transition(&txn, &resume, "superseded", false, now).await?;
            txn.commit().await.map_err(storage)?;
            return Ok(None);
        }
        let request = current_decision(&session, &decision)?;
        if !permission_roster_current(&txn, &session, request).await? {
            transition(&txn, &resume, "superseded", false, now).await?;
            txn.commit().await.map_err(storage)?;
            return Ok(None);
        }
        if !permission_work_current(&txn, &session, request).await? {
            return Ok(None);
        }
        validate_permission_target_on(&txn, &session, request).await?;
        if !crate::agent_subagent_store::check_child_action_on(&txn, &session)
            .await
            .map_err(storage)?
        {
            return Ok(None);
        }
        if session.turn_state.is_active() {
            return Ok(None);
        }
        desk_diagnose_core::agent_policy::require_current_policy(session.policy_revision)?;
        txn.commit().await.map_err(storage)?;
        Ok(Some(*session))
    }

    pub(super) async fn claim_permission_resume(
        &self,
        params: ClaimTurnParams,
    ) -> Result<PersistedAgentSession, ClaimError> {
        let Some(ClaimBinding {
            request_id,
            expected_version,
            grants,
        }) = &self.permission_resume
        else {
            return Err(ClaimError::Backend(invalid()));
        };
        if params.trigger_origin != TriggerOrigin::PermissionDecision
            || params.turn_id != turn_id(&params.conversation_id, request_id)
            || self.surface != AgentSessionSurface::AiAgent
        {
            return Err(ClaimError::Backend(invalid()));
        }
        let now = desk_utils::datetime::parse_rfc3339(&params.now)
            .map(desk_agent_data_store::datetime::to_database)
            .map_err(|_| ClaimError::Backend(invalid()))?;
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity)
            .await
            .map_err(|e| ClaimError::Backend(storage(e)))?;
        let row = find(&txn, &params.conversation_id)
            .await
            .map_err(|e| ClaimError::Backend(storage(e)))?
            .ok_or_else(|| ClaimError::Backend(invalid()))?;
        let mut session = permission_receipt::session(
            &row,
            &params.conversation_id,
            &params.actor_id,
            &params.device_id,
        )
        .map_err(ClaimError::Backend)?;
        if matches!(
            session.trigger_origin,
            TriggerOrigin::ScheduledContinuation | TriggerOrigin::ScheduledTask
        ) {
            return Err(ClaimError::Busy);
        }
        let (resume, decision) = record(&txn, &session, request_id)
            .await
            .map_err(ClaimError::Backend)?;
        if resume.state != "pending" {
            return Err(ClaimError::Busy);
        }
        // A grouped request resumes only once its whole group is decided.
        // Until then the row stays pending and nothing else is checked.
        if !session.permission_request_group_settled(request_id) {
            return Err(ClaimError::Busy);
        }
        if session.desktop.as_ref().is_some_and(|d| {
            !crate::desktop_assistance::global_desktop_assistance()
                .valid_action(&session.device_id, &d.binding(&session.conversation_id))
        }) && session.input_revision == decision.request_input_revision
        {
            crate::desktop_assistance::close_desktop_wait(&txn, &row, &mut session)
                .await
                .map_err(|e| ClaimError::Backend(e.into_agent_error()))?;
            txn.commit()
                .await
                .map_err(|e| ClaimError::Backend(storage(e)))?;
            return Err(ClaimError::Busy);
        }
        if (session.device_id.is_empty() && session.main_stopped)
            || session.input_revision != decision.request_input_revision
        {
            transition(&txn, &resume, "superseded", false, now)
                .await
                .map_err(ClaimError::Backend)?;
            txn.commit()
                .await
                .map_err(|e| ClaimError::Backend(storage(e)))?;
            return Err(ClaimError::Busy);
        }
        if *expected_version < 1
            || row.version != *expected_version
            || self.expected_input_revision != Some(session.input_revision)
            || session.client_conversation_id != self.client_conversation_id
            || session.turn_state.is_active()
        {
            return Err(ClaimError::Busy);
        }
        let request = current_decision(&session, &decision).map_err(ClaimError::Backend)?;
        if !permission_roster_current(&txn, &session, request)
            .await
            .map_err(ClaimError::Backend)?
        {
            transition(&txn, &resume, "superseded", false, now)
                .await
                .map_err(ClaimError::Backend)?;
            txn.commit()
                .await
                .map_err(|error| ClaimError::Backend(storage(error)))?;
            return Err(ClaimError::Busy);
        }
        if !permission_work_current(&txn, &session, request)
            .await
            .map_err(ClaimError::Backend)?
        {
            return Err(ClaimError::Busy);
        }
        validate_permission_target_on(&txn, &session, request)
            .await
            .map_err(ClaimError::Backend)?;
        if !crate::agent_subagent_store::check_child_action_on(&txn, &session)
            .await
            .map_err(|error| ClaimError::Backend(storage(error)))?
        {
            return Err(ClaimError::Busy);
        }
        let current_grants =
            crate::capability_grant_store::SignalCapabilityGrantStore::list_for_subject_on(
                &txn,
                &session.conversation_id,
                &session.actor_id,
                permission_device_id(&session, request),
            )
            .await
            .map_err(|e| ClaimError::Backend(storage(e)))?;
        if &current_grants != grants {
            return Err(ClaimError::Busy);
        }
        if let Err(error) = desk_diagnose_core::agent_policy::validate_permission_resume_claim(
            &session, &params, &decision,
        ) {
            // Caller parameters may be stale or forged; only a stored decision
            // that cannot authorize this resume ends it.
            if desk_diagnose_core::agent_policy::resume_decision_authorized(&session, &decision) {
                return Err(ClaimError::Backend(error));
            }
            // A stored decision that cannot authorize never becomes valid by
            // waiting. End it and tell the owner instead of rescanning it forever.
            transition(&txn, &resume, "failed", false, now)
                .await
                .map_err(ClaimError::Backend)?;
            let mut stopped = *session;
            if stopped.record_resume_stopped(&resume.permission_id, now.to_rfc3339()) {
                stopped.version = row
                    .version
                    .checked_add(1)
                    .ok_or_else(|| ClaimError::Backend(invalid()))?;
                let projection = super::AgentSessionProjection::from_session(&stopped);
                let encoded = stopped
                    .encode_json_for_storage()
                    .map_err(|_| ClaimError::Backend(invalid()))?;
                let changed = super::apply_projection_to_update(
                    agent_session::Entity::update_many()
                        .col_expr(agent_session::Column::StateJson, Expr::value(encoded))
                        .col_expr(agent_session::Column::Version, Expr::value(stopped.version))
                        .col_expr(agent_session::Column::UpdatedAt, Expr::value(now))
                        .filter(agent_session::Column::Id.eq(row.id))
                        .filter(agent_session::Column::Version.eq(row.version)),
                    &projection,
                )
                .exec(&txn)
                .await
                .map_err(|e| ClaimError::Backend(storage(e)))?;
                if changed.rows_affected != 1 {
                    return Err(ClaimError::Busy);
                }
                if let Some(identity) = stopped.agent_role.subagent() {
                    desk_agent_data_store::agent_view_clock::bump_on(
                        &txn,
                        &identity.root_conversation_id,
                    )
                    .await
                    .map_err(|e| ClaimError::Backend(storage(e)))?;
                }
            }
            txn.commit()
                .await
                .map_err(|e| ClaimError::Backend(storage(e)))?;
            log::warn!(
                "[permission-resume] continuation rejected and ended: request={request_id}, reason={}",
                error.message
            );
            return Err(ClaimError::Busy);
        }
        self.reconcile_context_selection(&mut session)
            .map_err(ClaimError::Backend)?;
        if let (Some(root), Some(request)) = (
            session.agent_role.workbench_id(),
            session.agent_role.workbench_request_id(),
        ) && !desk_diagnose_core::future::boxed(|| {
            crate::agent_run_event_store::main_requests::claim_workbench_on(
                &txn,
                &session.actor_id,
                root,
                request,
                now.timestamp_millis(),
            )
        })
        .await
        .map_err(ClaimError::Backend)?
        {
            return Err(ClaimError::Busy);
        }
        // The other requests of the group resume through this claim: their
        // decisions must belong to the current input, and their rows stop
        // waiting so they no longer hold the input slot.
        if !supersede_group_rows_on(&txn, &session, request_id, now)
            .await
            .map_err(ClaimError::Backend)?
        {
            transition(&txn, &resume, "superseded", false, now)
                .await
                .map_err(ClaimError::Backend)?;
            txn.commit()
                .await
                .map_err(|e| ClaimError::Backend(storage(e)))?;
            return Err(ClaimError::Busy);
        }
        // Release the call this approval paused in the same claim transaction:
        // only this resume dispatches it, and a failed claim rolls it back.
        session
            .claim_permission_resume(
                request_id,
                &params.turn_id,
                params.request_id,
                params.connection_id,
                params.policy_revision,
                params.current_pdp_scope,
                params.now,
            )
            .map_err(|error| match error {
                desk_diagnose_core::session::ResumeClaimError::Release => {
                    ClaimError::Backend(invalid())
                }
                desk_diagnose_core::session::ResumeClaimError::Busy
                | desk_diagnose_core::session::ResumeClaimError::GroupPending => ClaimError::Busy,
            })?;
        session.version = row
            .version
            .checked_add(1)
            .ok_or_else(|| ClaimError::Backend(invalid()))?;
        let projection = super::AgentSessionProjection::from_session(&session);
        let encoded = session
            .encode_json_for_storage()
            .map_err(|_| ClaimError::Backend(invalid()))?;
        let changed = super::apply_projection_to_update(
            agent_session::Entity::update_many()
                .col_expr(agent_session::Column::StateJson, Expr::value(encoded))
                .col_expr(agent_session::Column::Version, Expr::value(session.version))
                .col_expr(
                    agent_session::Column::LeaseToken,
                    Expr::value(
                        i64::try_from(session.lease_token)
                            .map_err(|_| ClaimError::Backend(invalid()))?,
                    ),
                )
                .col_expr(
                    agent_session::Column::LeaseDeadline,
                    Expr::value(Some(
                        now + desk_agent_data_store::datetime::database_interval(
                            jiff::SignedDuration::from_secs(LEASE_TTL_SECS),
                        ),
                    )),
                )
                .col_expr(agent_session::Column::UpdatedAt, Expr::value(now))
                .filter(agent_session::Column::Id.eq(row.id))
                .filter(agent_session::Column::Version.eq(row.version)),
            &projection,
        )
        .exec(&txn)
        .await
        .map_err(|e| ClaimError::Backend(storage(e)))?;
        if changed.rows_affected != 1 {
            return Err(ClaimError::Busy);
        }
        transition(&txn, &resume, "started", true, now)
            .await
            .map_err(ClaimError::Backend)?;
        // The paused input may already be sealed. Bind the released call
        // to the decision's lease in the same transaction as its claim.
        desk_diagnose_core::future::checked_boxed(|| {
            desk_agent_data_store::snapshot_input::claim(&txn, &session, request_id)
        })
        .await
        .map_err(|e| ClaimError::Backend(storage(e)))?;
        if let Some(identity) = session.agent_role.subagent() {
            desk_agent_data_store::agent_view_clock::bump_on(&txn, &identity.root_conversation_id)
                .await
                .map_err(|e| ClaimError::Backend(storage(e)))?;
        }
        txn.commit()
            .await
            .map_err(|e| ClaimError::Backend(storage(e)))?;
        Ok(*session)
    }
}

/// Consume the original decision inside the scheduler's task/session/run transaction.
/// This neither creates grants nor writes a session or occurrence lease.
pub(crate) async fn consume_scheduled_decision_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request_id: &str,
    expected_grants: &[desk_agent_protocol::capability_grant::CapabilityGrant],
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), AgentError> {
    if !matches!(
        session.trigger_origin,
        TriggerOrigin::ScheduledContinuation | TriggerOrigin::ScheduledTask
    ) || session.turn_state != TurnState::Idle
    {
        return Err(invalid());
    }
    let (resume, decision) = record(txn, session, request_id).await?;
    if resume.state != "pending" || session.input_revision != decision.request_input_revision {
        return Err(invalid());
    }
    current_decision(session, &decision)?;
    let grants = crate::capability_grant_store::SignalCapabilityGrantStore::list_for_session_on(
        txn,
        &session.conversation_id,
        &session.actor_id,
        &session.device_id,
    )
    .await
    .map_err(storage)?;
    if grants != expected_grants {
        return Err(invalid());
    }
    desk_diagnose_core::agent_policy::require_current_policy(session.policy_revision)?;
    transition(txn, &resume, "started", true, now).await?;
    if session.trigger_origin == TriggerOrigin::ScheduledTask {
        let changed = resume::Entity::update_many()
            .col_expr(
                resume::Column::TurnId,
                Expr::value(session.current_turn_id.clone()),
            )
            .filter(resume::Column::Id.eq(resume.id))
            .filter(resume::Column::Version.eq(resume.version.checked_add(1).ok_or_else(invalid)?))
            .filter(resume::Column::State.eq("started"))
            .exec(txn)
            .await
            .map_err(storage)?;
        if changed.rows_affected != 1 {
            return Err(invalid());
        }
    }
    Ok(())
}

/// Resolve an already consumed decision without changing authority.
/// The caller holds the schedule/session/run fence and supplies the persisted session.
pub(crate) async fn scheduled_decision_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
) -> Result<Option<String>, AgentError> {
    if session.turn_state != TurnState::Running {
        return Err(invalid());
    }
    Ok(scheduled_record_on(txn, session)
        .await?
        .map(|row| row.request_id))
}

/// Finish only the current consumed approval in the occurrence transaction.
pub(crate) async fn settle_scheduled_decision_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), AgentError> {
    if !matches!(session.turn_state, TurnState::Idle | TurnState::Failed) {
        return Err(invalid());
    }
    if let Some(row) = scheduled_record_on(txn, session).await? {
        transition(txn, &row, "settled", true, now).await?;
    }
    Ok(())
}

async fn scheduled_record_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
) -> Result<Option<resume::Model>, AgentError> {
    if session.trigger_origin != TriggerOrigin::ScheduledContinuation {
        return Err(invalid());
    }
    let run_id = session.current_request_id.as_deref().ok_or_else(invalid)?;
    let current_turn = session.current_turn_id.as_deref().ok_or_else(invalid)?;
    if current_turn == format!("{run_id}-turn") {
        return Ok(None);
    }
    let rows = resume::Entity::find()
        .filter(resume::Column::RunId.eq(&session.conversation_id))
        .filter(resume::Column::ActorId.eq(&session.actor_id))
        .filter(resume::Column::DeviceId.eq(&session.device_id))
        .filter(resume::Column::TurnId.eq(current_turn))
        .limit(2)
        .all(txn)
        .await
        .map_err(storage)?;
    if rows.len() != 1 {
        return Err(invalid());
    }
    let (row, decision) = record(txn, session, &rows[0].request_id).await?;
    if row.state != "started" || session.input_revision != decision.request_input_revision {
        return Err(invalid());
    }
    current_decision(session, &decision)?;
    Ok(Some(row))
}

/// Settle only the original decision consumed by the task's current segment.
pub(crate) async fn settle_fresh_decision_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request_id: &str,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), AgentError> {
    if session.trigger_origin != TriggerOrigin::ScheduledTask {
        return Err(invalid());
    }
    let (row, decision) = record(txn, session, request_id).await?;
    current_decision(session, &decision)?;
    if row.state != "started" || row.turn_id != session.current_turn_id {
        return Err(invalid());
    }
    let changed = resume::Entity::update_many()
        .col_expr(resume::Column::State, Expr::value("settled"))
        .col_expr(
            resume::Column::Version,
            Expr::value(row.version.checked_add(1).ok_or_else(invalid)?),
        )
        .col_expr(resume::Column::UpdatedAt, Expr::value(now))
        .filter(resume::Column::Id.eq(row.id))
        .filter(resume::Column::Version.eq(row.version))
        .filter(resume::Column::State.eq("started"))
        .exec(txn)
        .await
        .map_err(storage)?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    Ok(())
}

/// Close an unconsumed owner decision without rewriting its immutable receipt.
pub(crate) async fn close_fresh_wait_decision_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request_id: &str,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), AgentError> {
    if session.trigger_origin != TriggerOrigin::ScheduledTask {
        return Err(invalid());
    }
    close_wait_decision_on(txn, session, request_id, now).await
}

pub(crate) async fn close_wait_decision_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request_id: &str,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), AgentError> {
    if !matches!(
        session.trigger_origin,
        TriggerOrigin::ScheduledTask | TriggerOrigin::ScheduledContinuation
    ) {
        return Err(invalid());
    }
    if permission_receipt::decided_on(txn, session, request_id)
        .await?
        .is_none()
    {
        return Ok(());
    }
    let (row, decision) = record(txn, session, request_id).await?;
    current_decision(session, &decision)?;
    if row.state != "pending" {
        return Err(invalid());
    }
    transition(txn, &row, "superseded", false, now).await
}

/// Recover a pause only from its original durable request/decision events.
pub(crate) async fn verify_fresh_wait_request_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    request_id: &str,
) -> Result<(), AgentError> {
    if session.trigger_origin != TriggerOrigin::ScheduledTask {
        return Err(invalid());
    }
    let mut expected = permission_receipt::requested_on(txn, session, request_id)
        .await?
        .request;
    if let Some(decision) = permission_receipt::decided_on(txn, session, request_id).await? {
        let (row, original) = record(txn, session, request_id).await?;
        if row.state != "pending" || original != decision {
            return Err(invalid());
        }
        expected
            .apply_user_decision(&decision.items)
            .map_err(|_| invalid())?;
    }
    if !session.permission_requests.contains(&expected) {
        return Err(invalid());
    }
    Ok(())
}
