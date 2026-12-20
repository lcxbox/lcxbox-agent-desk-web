//! OSS session rows and stores for the shared schedule rules. One write
//! transaction serializes writers, so the lock hooks are no-ops.
use super::{ScheduleStore, ScheduleStoreError};
use crate::config::connection::DatabaseTransaction;
use crate::entity::{
    agent_action_item, agent_exec_task, agent_goal_run as goal_row, agent_run_event, agent_session,
};
use desk_agent_data_store::schedule::session::{
    ActionClass, ActionFilter, ActionView, LockError, OrgMode, ScheduleHostStores, ScheduleLocks,
    SessionGuard, SessionKey, SessionPatch, SessionRow, SessionRows, TouchColumn,
};
use desk_diagnose_core::{
    file_scope::transaction::{self, FileScopeReceipt},
    session::PersistedAgentSession,
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect, Select, Set,
    sea_query::Expr,
};

/// The OSS host for shared schedule rules.
pub(crate) struct SignalScheduleHost;

fn row(model: agent_session::Model) -> SessionRow<agent_session::Model> {
    SessionRow {
        id: model.id,
        conversation_id: model.conversation_id.clone(),
        actor_id: model.actor_id.clone(),
        device_id: model.device_id.clone(),
        state_json: model.state_json.clone(),
        version: model.version,
        lease_token: model.lease_token,
        lease_deadline_ms: model.lease_deadline.map(|at| at.timestamp_millis()),
        personal: true,
        turn_state: Some(model.turn_state.clone()),
        raw: model,
    }
}

fn guarded<Q: QueryFilter>(mut query: Q, guard: &SessionGuard<'_>) -> Q {
    if let Some(id) = guard.id {
        query = query.filter(agent_session::Column::Id.eq(id));
    }
    if let Some(conversation) = guard.conversation {
        query = query.filter(agent_session::Column::ConversationId.eq(conversation));
    }
    if let Some(actor) = guard.actor {
        query = query.filter(agent_session::Column::ActorId.eq(actor));
    }
    if let Some(device) = guard.device {
        query = query.filter(agent_session::Column::DeviceId.eq(device));
    }
    if let Some(version) = guard.version {
        query = query.filter(agent_session::Column::Version.eq(version));
    }
    if let Some(token) = guard.lease_token {
        query = query.filter(agent_session::Column::LeaseToken.eq(token));
    }
    if let Some(state) = guard.state_json {
        query = query.filter(agent_session::Column::StateJson.eq(state));
    }
    if guard.lease_deadline_null {
        query = query.filter(agent_session::Column::LeaseDeadline.is_null());
    }
    query
}

#[async_trait::async_trait]
impl<C: ConnectionTrait> ScheduleLocks<C> for SignalScheduleHost {
    async fn lock_conversation(&self, _: &C, _: &str) -> Result<(), DbErr> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl<C: ConnectionTrait> SessionRows<C> for SignalScheduleHost {
    type Row = agent_session::Model;

    async fn find_session(
        &self,
        txn: &C,
        key: SessionKey<'_>,
        _: OrgMode,
        exclusive: bool,
    ) -> Result<Option<SessionRow<agent_session::Model>>, DbErr> {
        let mut query: Select<agent_session::Entity> = match key {
            SessionKey::Id(id) => agent_session::Entity::find_by_id(id),
            SessionKey::Source {
                conversation,
                actor,
                device,
            } => agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(conversation))
                .filter(agent_session::Column::ActorId.eq(actor))
                .filter(agent_session::Column::DeviceId.is_in([device, ""])),
            SessionKey::Conversation {
                conversation,
                actor,
                device,
            } => {
                let mut query = agent_session::Entity::find()
                    .filter(agent_session::Column::ConversationId.eq(conversation));
                if let Some(actor) = actor {
                    query = query.filter(agent_session::Column::ActorId.eq(actor));
                }
                if let Some(device) = device {
                    query = query.filter(agent_session::Column::DeviceId.eq(device));
                }
                query
            }
        };
        if exclusive {
            query = query.lock_exclusive();
        }
        Ok(query.one(txn).await?.map(row))
    }

    async fn touch_session(
        &self,
        txn: &C,
        column: TouchColumn,
        guard: SessionGuard<'_>,
    ) -> Result<u64, DbErr> {
        let column = match column {
            TouchColumn::Version => agent_session::Column::Version,
            TouchColumn::LeaseToken => agent_session::Column::LeaseToken,
        };
        let update = agent_session::Entity::update_many().col_expr(column, Expr::col(column));
        Ok(guarded(update, &guard).exec(txn).await?.rows_affected)
    }

    async fn write_session(
        &self,
        txn: &C,
        guard: SessionGuard<'_>,
        patch: SessionPatch<'_>,
    ) -> Result<u64, DbErr> {
        let mut update = agent_session::Entity::update_many();
        if let Some(state) = patch.state_json {
            update = update.col_expr(agent_session::Column::StateJson, Expr::value(state));
        }
        if let Some(version) = patch.version {
            update = update.col_expr(agent_session::Column::Version, Expr::value(version));
        }
        if let Some(token) = patch.lease_token {
            update = update.col_expr(agent_session::Column::LeaseToken, Expr::value(token));
        }
        if let Some(deadline) = patch.lease_deadline_ms {
            let deadline = deadline
                .map(sea_orm::prelude::DateTimeUtc::from_timestamp_millis)
                .map(|at| at.ok_or_else(|| DbErr::Custom("invalid lease deadline".into())))
                .transpose()?;
            update = update.col_expr(agent_session::Column::LeaseDeadline, Expr::value(deadline));
        }
        if let Some(at) = patch.updated_at_ms {
            let at = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(at)
                .ok_or_else(|| DbErr::Custom("invalid update time".into()))?;
            update = update.col_expr(agent_session::Column::UpdatedAt, Expr::value(at));
        }
        if let Some(proj) = patch.projection {
            update = crate::agent_session_store::apply_projection_to_update(update, proj);
        } else if let Some(state) = patch.turn_state {
            update = update.col_expr(agent_session::Column::TurnState, Expr::value(state));
        }
        Ok(guarded(update, &guard).exec(txn).await?.rows_affected)
    }
}

#[async_trait::async_trait]
impl ScheduleHostStores<DatabaseTransaction> for SignalScheduleHost {
    fn action_class(&self, status: &str) -> ActionClass {
        Self::action_class(status)
    }

    type Action = agent_action_item::Model;
    type NativeScope = crate::agent_data_store::NativeStatusScope;

    async fn find_actions(
        &self,
        txn: &DatabaseTransaction,
        conversation: &str,
        filter: ActionFilter<'_>,
        exclusive: bool,
    ) -> Result<Vec<ActionView<agent_action_item::Model>>, DbErr> {
        let mut query = action_query(conversation, filter);
        if exclusive {
            query = query.lock_exclusive();
        }
        action_views(txn, query.all(txn).await?).await
    }

    async fn find_action(
        &self,
        txn: &DatabaseTransaction,
        conversation: &str,
        filter: ActionFilter<'_>,
        exclusive: bool,
    ) -> Result<Option<ActionView<agent_action_item::Model>>, DbErr> {
        let mut query = action_query(conversation, filter);
        if exclusive {
            query = query.lock_exclusive();
        }
        Ok(
            action_views(txn, query.one(txn).await?.into_iter().collect())
                .await?
                .pop(),
        )
    }

    async fn verify_manual_outbox(
        &self,
        txn: &DatabaseTransaction,
        action: &ActionView<agent_action_item::Model>,
        execution_id: &str,
        requested: bool,
    ) -> Result<(), ScheduleStoreError> {
        use crate::entity::agent_capability_dispatch_outbox as outbox_row;
        let outbox = outbox_row::Entity::find()
            .filter(outbox_row::Column::WorkId.eq(action.id))
            .filter(outbox_row::Column::DispatchId.eq(execution_id))
            .lock_exclusive()
            .one(txn)
            .await?
            .ok_or(ScheduleStoreError::Conflict)?;
        let payload: crate::capability_grant_store::CapabilityDispatchPayload =
            serde_json::from_str(&outbox.payload_json).map_err(|_| ScheduleStoreError::Invalid)?;
        if payload.work_id != action.id
            || payload.dispatch_id != execution_id
            || (requested
                && outbox.state != crate::capability_grant_store::DISPATCH_OUTBOX_OUTCOME_UNKNOWN)
        {
            return Err(ScheduleStoreError::Conflict);
        }
        Ok(())
    }

    async fn resolve_unknown_action(
        &self,
        txn: &DatabaseTransaction,
        action: &ActionView<agent_action_item::Model>,
        at_ms: i64,
    ) -> Result<bool, DbErr> {
        let at = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(at_ms)
            .ok_or_else(|| DbErr::Custom("invalid resolution time".into()))?;
        let changed = agent_action_item::Entity::update_many()
            .set(agent_action_item::ActiveModel {
                manual_resolved_at: Set(Some(at)),
                updated_at: Set(at),
                ..Default::default()
            })
            .filter(agent_action_item::Column::Id.eq(action.id))
            .filter(
                agent_action_item::Column::Status
                    .eq(crate::capability_grant_store::CAPABILITY_WORK_OUTCOME_UNKNOWN),
            )
            .exec(txn)
            .await?;
        Ok(changed.rows_affected == 1)
    }

    async fn list_task_grants(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
    ) -> Result<Vec<desk_agent_protocol::capability_grant::CapabilityGrant>, DbErr> {
        crate::capability_grant_store::SignalCapabilityGrantStore::list_for_subject_on(
            txn,
            &session.conversation_id,
            &session.actor_id,
            &session.device_id,
        )
        .await
    }

    async fn close_fresh_wait_decision(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
        request_id: &str,
        now_ms: i64,
    ) -> Result<(), LockError> {
        let now = desk_agent_data_store::schedule::session::timestamp(now_ms)
            .map_err(|_| LockError::Denied)?;
        crate::agent_session_store::permission_resume::close_fresh_wait_decision_on(
            txn, session, request_id, now,
        )
        .await
        .map_err(|_| LockError::Denied)
    }

    async fn restore_completed_calls(
        &self,
        txn: &DatabaseTransaction,
        work: &crate::entity::agent_schedule_run::Model,
        session: &mut PersistedAgentSession,
        now_ms: i64,
    ) -> Result<bool, ScheduleStoreError> {
        let now = desk_agent_data_store::schedule::session::timestamp(now_ms)?;
        let context = super::TaskReceiptContext::load(txn, work).await?;
        let finished_at = now.to_rfc3339();
        Ok(desk_diagnose_core::future::send_phase(|| {
            crate::capability_grant_store::fresh_recovery::restore_completed_calls(
                txn,
                session,
                &context,
                &finished_at,
            )
        })
        .await?)
    }

    async fn open_native_scope(
        &self,
        txn: &DatabaseTransaction,
        actor: &str,
        device: &str,
        root: &str,
    ) -> Result<Option<Box<Self::NativeScope>>, DbErr> {
        crate::agent_data_store::native_scope_on(txn, actor, device, root).await
    }

    async fn capture_native_scope(
        &self,
        txn: &DatabaseTransaction,
        scope: &Self::NativeScope,
    ) -> Result<(), DbErr> {
        scope.capture_on(txn).await
    }

    fn action_matches_identity(
        &self,
        action: &ActionView<agent_action_item::Model>,
        identity: &desk_diagnose_core::session::ActionIdentity,
    ) -> bool {
        use desk_diagnose_core::session::WorkKind;
        match identity.kind {
            WorkKind::ComputerAction => identity.work_id == action.id,
            WorkKind::CapabilityProvider => {
                identity.work_id == action.id
                    && identity.action_request_id == action.raw.action_request_id
            }
            WorkKind::AgentExec => identity.action_request_id == action.raw.action_request_id,
            _ => false,
        }
    }

    async fn has_open_exec_tasks(
        &self,
        txn: &DatabaseTransaction,
        conversation: &str,
        session: &PersistedAgentSession,
        allow_result: bool,
    ) -> Result<bool, DbErr> {
        use crate::entity::agent_exec_task;
        let executions = agent_exec_task::Entity::find()
            .filter(agent_exec_task::Column::ConversationId.eq(conversation))
            .all(txn)
            .await?;
        Ok(executions.iter().any(|execution| {
            execution.status != "done"
                && execution.run_mode != crate::agent_exec_store::RUN_MODE_BACKGROUND
                && !(allow_result
                    && session.execution_state.tasks().into_iter().any(|action| {
                        action.kind == desk_diagnose_core::session::WorkKind::AgentExec
                            && action.work_id == execution.id
                            && action.action_request_id == execution.exec_request_id
                            && action.execution_id == execution.execution_generation
                    }))
        }))
    }

    async fn reconcile_scheduled_actions(
        &self,
        txn: &DatabaseTransaction,
        session: &mut PersistedAgentSession,
        now_ms: i64,
    ) -> Result<(), LockError> {
        let now = u64::try_from(now_ms).map_err(|_| LockError::Denied)?;
        crate::capability_grant_store::scheduled_recovery::reconcile_on(txn, session, now)
            .await
            .map_err(LockError::Backend)
    }

    async fn settle_scheduled_decision(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
        now_ms: i64,
    ) -> Result<(), LockError> {
        let now = desk_agent_data_store::schedule::session::timestamp(now_ms)
            .map_err(|_| LockError::Denied)?;
        crate::agent_session_store::permission_resume::settle_scheduled_decision_on(
            txn, session, now,
        )
        .await
        .map_err(|_| LockError::Denied)
    }

    async fn settle_fresh_decision(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
        request_id: &str,
        now_ms: i64,
    ) -> Result<(), LockError> {
        let now = desk_agent_data_store::schedule::session::timestamp(now_ms)
            .map_err(|_| LockError::Denied)?;
        crate::agent_session_store::permission_resume::settle_fresh_decision_on(
            txn, session, request_id, now,
        )
        .await
        .map_err(|_| LockError::Denied)
    }

    async fn lock_task_subject(
        &self,
        _: &DatabaseTransaction,
        _: i32,
        _: &str,
        _: &str,
    ) -> Result<(), ScheduleStoreError> {
        Ok(())
    }

    async fn lock_root_children(
        &self,
        _: &DatabaseTransaction,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DbErr> {
        Ok(())
    }

    async fn verify_fresh_wait_request(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
        request_id: &str,
    ) -> Result<(), LockError> {
        crate::agent_session_store::permission_resume::verify_fresh_wait_request_on(
            txn, session, request_id,
        )
        .await
        .map_err(|_| LockError::Denied)
    }

    fn decode_creation(
        &self,
        row: &crate::entity::agent_delegation_group::Model,
    ) -> Result<desk_diagnose_core::subagent::creation::CreationEnvelope, DbErr> {
        crate::agent_subagent_store::decode_creation(row)
    }

    async fn directory_receipt(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
        request_id: &str,
    ) -> Result<FileScopeReceipt, ScheduleStoreError> {
        let subject = session
            .file_scope_subject(
                &session.actor_id,
                &session.device_id,
                &session.conversation_id,
            )
            .map_err(|_| ScheduleStoreError::Invalid)?;
        let stored = agent_run_event::Entity::find()
            .filter(
                agent_run_event::Column::EventId
                    .eq(transaction::receipt_event_id(&subject, request_id)),
            )
            .one(txn)
            .await?
            .ok_or(ScheduleStoreError::NotFound)?;
        let receipt: FileScopeReceipt =
            serde_json::from_str(&stored.payload_json).map_err(|_| ScheduleStoreError::Invalid)?;
        if stored.kind != transaction::FILE_SCOPE_EVENT_KIND
            || stored.payload_schema_version != 1
            || stored.run_id != session.conversation_id
            || stored.event_id != receipt.event_id
            || i64::try_from(receipt.event_seq).ok() != Some(stored.event_seq)
            || receipt.update.subject != subject
            || receipt.update.client_request_id != request_id
            || stored.actor_id.as_deref() != Some(session.actor_id.as_str())
            || stored.correlation_id.as_deref() != Some(request_id)
        {
            return Err(ScheduleStoreError::Conflict);
        }
        Ok(receipt)
    }

    async fn lock_child_source(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
    ) -> Result<(), DbErr> {
        crate::agent_subagent_store::lock_child_source_on(txn, session).await
    }

    async fn owns_device(&self, _: &DatabaseTransaction, _: i32, _: &str) -> Result<bool, DbErr> {
        Ok(true)
    }

    /// Settled actions and finished exec tasks only; unresolved effects other
    /// than background services block.
    async fn has_open_actions(
        &self,
        txn: &DatabaseTransaction,
        conversation: &str,
    ) -> Result<bool, DbErr> {
        let actions = agent_action_item::Entity::find()
            .filter(agent_action_item::Column::ConversationId.eq(conversation))
            .lock_exclusive()
            .all(txn)
            .await?;
        Ok(action_views(txn, actions).await?.iter().any(|action| {
            !action.service
                && !matches!(
                    action.raw.status.as_str(),
                    "done"
                        | "rejected"
                        | "expired"
                        | "cancelled"
                        | "capability_succeeded"
                        | "capability_failed"
                        | "capability_superseded_before_intent"
                        | "capability_revoked_before_intent"
                )
        }) || agent_exec_task::Entity::find()
            .filter(agent_exec_task::Column::ConversationId.eq(conversation))
            .filter(agent_exec_task::Column::Status.ne("done"))
            .filter(
                agent_exec_task::Column::RunMode.ne(crate::agent_exec_store::RUN_MODE_BACKGROUND),
            )
            .lock_exclusive()
            .one(txn)
            .await?
            .is_some())
    }

    async fn withdraw_unsent_on(
        &self,
        txn: &DatabaseTransaction,
        conversation: &str,
        turn: &str,
        now_ms: i64,
    ) -> Result<(), DbErr> {
        let now = u64::try_from(now_ms).map_err(|_| DbErr::Custom("invalid clock".into()))?;
        for work in agent_action_item::Entity::find()
            .filter(agent_action_item::Column::ConversationId.eq(conversation))
            .filter(agent_action_item::Column::TurnId.eq(turn))
            .filter(
                agent_action_item::Column::Status
                    .eq(crate::capability_grant_store::CAPABILITY_WORK_PREPARED),
            )
            .filter(agent_action_item::Column::CancelRequestedAt.is_not_null())
            .all(txn)
            .await?
        {
            crate::capability_grant_store::scheduled_recovery::prepared::withdraw_on(
                txn, &work, now,
            )
            .await?;
        }
        Ok(())
    }

    async fn close_wait_decision(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
        request_id: &str,
        now_ms: i64,
    ) -> Result<(), ScheduleStoreError> {
        let timestamp = desk_agent_data_store::schedule::session::timestamp(now_ms)?;
        crate::agent_session_store::permission_resume::close_wait_decision_on(
            txn, session, request_id, timestamp,
        )
        .await
        .map_err(|_| ScheduleStoreError::Conflict)
    }

    async fn lock_permission_owner(
        &self,
        _: &DatabaseTransaction,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), LockError> {
        Ok(())
    }

    async fn consume_scheduled_decision(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
        request_id: &str,
        grants: &[desk_agent_protocol::capability_grant::CapabilityGrant],
        now_ms: i64,
    ) -> Result<(), LockError> {
        let now = desk_agent_data_store::schedule::session::timestamp(now_ms)
            .map_err(|_| LockError::Denied)?;
        crate::agent_session_store::permission_resume::consume_scheduled_decision_on(
            txn, session, request_id, grants, now,
        )
        .await
        .map_err(|_| LockError::Denied)
    }

    async fn agent_data_limits(
        &self,
        txn: &DatabaseTransaction,
    ) -> Result<Box<desk_agent_protocol::ai_agent::limits::AgentDataLimits>, DbErr> {
        Ok(crate::agent_data_config::policy(txn).await.limits)
    }

    async fn initialize_continuation_group(
        &self,
        txn: &DatabaseTransaction,
        session: &mut PersistedAgentSession,
        now_ms: i64,
    ) -> Result<(), DbErr> {
        crate::agent_subagent_store::initialize_continuation_group_on(txn, session, now_ms).await
    }

    async fn active_goal_conflict(
        &self,
        txn: &DatabaseTransaction,
        conversation: &str,
        owner: i32,
        device: Option<&str>,
    ) -> Result<bool, DbErr> {
        let mut query = goal_row::Entity::find()
            .filter(goal_row::Column::ConversationId.eq(conversation))
            .filter(goal_row::Column::ActorId.eq(owner.to_string()))
            .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]));
        if let Some(device) = device {
            query = query.filter(goal_row::Column::DeviceId.eq(device));
        }
        Ok(query.one(txn).await?.is_some())
    }

    fn account_owner(&self, owner: i32) -> bool {
        owner == crate::control_authorizer::SINGLE_ACCOUNT_USER_ID
    }

    async fn original_read_context(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
    ) -> Result<
        Option<desk_diagnose_core::input_read_context::ReadContextSelection>,
        ScheduleStoreError,
    > {
        crate::agent_run_event_store::input_context::original_on(txn, session)
            .await
            .map_err(|_| ScheduleStoreError::Invalid)
    }

    async fn definition_instructions(
        &self,
        txn: &DatabaseTransaction,
        owner: i32,
    ) -> Result<
        desk_agent_protocol::ai_agent::user_instructions::UserInstructions,
        desk_agent_data_store::AgentStoreError,
    > {
        use crate::config::ConfigConnection;
        let actor = owner.to_string();
        crate::agent_data_store::ensure_runtime_on(txn, &actor).await?;
        Ok(txn.config_read().await.agent_user_instructions.clone())
    }

    async fn record_prompt_retention(
        &self,
        txn: &DatabaseTransaction,
        task: &mut super::entity::Model,
        session: &PersistedAgentSession,
        parent: &desk_diagnose_core::chat::ChatMessage,
    ) -> Result<(), ScheduleStoreError> {
        desk_diagnose_core::future::send_phase(|| {
            ScheduleStore::record_prompt_retention_on(txn, task, session, parent)
        })
        .await
    }

    async fn validate_model_control(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
        call: &desk_diagnose_core::chat::ToolCall,
    ) -> Result<(), DbErr> {
        crate::model_egress_store::SignalModelEgressStore::validate_control_on(txn, session, call)
            .await
    }

    async fn open_for_proposal_review(
        &self,
        txn: &DatabaseTransaction,
        row: &agent_session::Model,
        session: &mut PersistedAgentSession,
        now_ms: u64,
    ) -> Result<bool, DbErr> {
        crate::agent_approval_store::open_default_review_on(txn, row, session, now_ms).await
    }

    async fn skill_proposal_source(
        &self,
        txn: &DatabaseTransaction,
        session: &PersistedAgentSession,
        parent: &desk_diagnose_core::chat::ChatMessage,
    ) -> Result<
        Option<(
            desk_agent_protocol::ai_agent::source::SourceUsePolicy,
            desk_diagnose_core::ai_agent::source_registry::NativeDerivedInputPolicy,
        )>,
        ScheduleStoreError,
    > {
        desk_diagnose_core::future::send_phase(|| {
            ScheduleStore::model_output_source_on(txn, session, parent)
        })
        .await
    }

    async fn check_resume_retention(
        &self,
        txn: &DatabaseTransaction,
        spec: &desk_agent_protocol::schedule::ScheduleSpec,
        now_ms: i64,
    ) -> Result<desk_agent_protocol::schedule::ScheduleSpec, ScheduleStoreError> {
        super::check_resume_retention(txn, spec, now_ms).await
    }

    async fn owner_prompt_retention(
        &self,
        txn: &DatabaseTransaction,
        actor: &str,
        device: &str,
    ) -> Result<String, ScheduleStoreError> {
        desk_diagnose_core::future::send_phase(|| {
            ScheduleStore::owner_prompt_retention_on(txn, actor, device)
        })
        .await
    }
}

impl SignalScheduleHost {
    /// Raw statuses of a class that a lookup can exclude in SQL.
    fn class_statuses(class: ActionClass) -> &'static [&'static str] {
        use crate::capability_grant_store::{
            CAPABILITY_WORK_DISPATCHING, CAPABILITY_WORK_FAILED, CAPABILITY_WORK_OUTCOME_UNKNOWN,
            CAPABILITY_WORK_REVOKED, CAPABILITY_WORK_SUCCEEDED, CAPABILITY_WORK_SUPERSEDED,
        };
        match class {
            ActionClass::Succeeded => &[CAPABILITY_WORK_SUCCEEDED],
            ActionClass::Failed => &[CAPABILITY_WORK_FAILED],
            ActionClass::Withdrawn => &[CAPABILITY_WORK_SUPERSEDED, CAPABILITY_WORK_REVOKED],
            ActionClass::LegacyClosed => &["done", "rejected", "expired", "cancelled"],
            ActionClass::OutcomeUnknown => &[CAPABILITY_WORK_OUTCOME_UNKNOWN],
            ActionClass::Dispatching => &[CAPABILITY_WORK_DISPATCHING],
            ActionClass::Open => unreachable!("open statuses are not enumerable"),
        }
    }

    /// Action-item status classes. Rows from the earlier action vocabulary
    /// (done, rejected, expired, cancelled) are `LegacyClosed`.
    pub(crate) fn action_class(status: &str) -> ActionClass {
        use crate::capability_grant_store::{
            CAPABILITY_WORK_DISPATCHING, CAPABILITY_WORK_FAILED, CAPABILITY_WORK_OUTCOME_UNKNOWN,
            CAPABILITY_WORK_REVOKED, CAPABILITY_WORK_SUCCEEDED, CAPABILITY_WORK_SUPERSEDED,
        };
        match status {
            CAPABILITY_WORK_SUCCEEDED => ActionClass::Succeeded,
            CAPABILITY_WORK_FAILED => ActionClass::Failed,
            CAPABILITY_WORK_SUPERSEDED | CAPABILITY_WORK_REVOKED => ActionClass::Withdrawn,
            "done" | "rejected" | "expired" | "cancelled" => ActionClass::LegacyClosed,
            CAPABILITY_WORK_OUTCOME_UNKNOWN => ActionClass::OutcomeUnknown,
            CAPABILITY_WORK_DISPATCHING => ActionClass::Dispatching,
            _ => ActionClass::Open,
        }
    }
}

fn action_query(conversation: &str, filter: ActionFilter<'_>) -> Select<agent_action_item::Entity> {
    let mut query = agent_action_item::Entity::find()
        .filter(agent_action_item::Column::ConversationId.eq(conversation));
    if let Some(kind) = filter.kind {
        query = query.filter(agent_action_item::Column::Kind.eq(kind));
    }
    if let Some(class) = filter.exclude {
        query = query.filter(
            agent_action_item::Column::Status
                .is_not_in(SignalScheduleHost::class_statuses(class).iter().copied()),
        );
    }
    if filter.not_cancel_requested {
        query = query.filter(agent_action_item::Column::CancelRequestedAt.is_null());
    }
    if let Some(turn) = filter.turn {
        query = query.filter(agent_action_item::Column::TurnId.eq(turn));
    }
    query
}

/// Action views of OSS rows; a command row is a service when its execution
/// task runs in the background.
async fn action_views(
    txn: &DatabaseTransaction,
    models: Vec<agent_action_item::Model>,
) -> Result<Vec<ActionView<agent_action_item::Model>>, DbErr> {
    let requests: Vec<&str> = models
        .iter()
        .filter_map(|model| model.exec_request_id.as_deref())
        .collect();
    let services: std::collections::HashSet<String> = if requests.is_empty() {
        Default::default()
    } else {
        agent_exec_task::Entity::find()
            .select_only()
            .column(agent_exec_task::Column::ExecRequestId)
            .filter(agent_exec_task::Column::ExecRequestId.is_in(requests))
            .filter(
                agent_exec_task::Column::RunMode.eq(crate::agent_exec_store::RUN_MODE_BACKGROUND),
            )
            .into_tuple()
            .all(txn)
            .await?
            .into_iter()
            .collect()
    };
    Ok(models
        .into_iter()
        .map(|model| {
            let service = model
                .exec_request_id
                .as_ref()
                .is_some_and(|request| services.contains(request));
            action_view(model, service)
        })
        .collect())
}

fn action_view(
    model: agent_action_item::Model,
    service: bool,
) -> ActionView<agent_action_item::Model> {
    ActionView {
        service,
        id: model.id,
        kind: model.kind.clone(),
        class: SignalScheduleHost::action_class(&model.status),
        conversation_id: model.conversation_id.clone(),
        turn_id: model.turn_id.clone(),
        actor_id: model.actor_id.clone(),
        target_device_id: model.target_device_id.clone(),
        action_request_id: Some(model.action_request_id.clone()),
        execution_id: model.execution_id.clone(),
        tool_call_id: model.tool_call_id.clone(),
        has_result: model.result_json.is_some(),
        is_side_effecting: model.is_side_effecting,
        dispatch_intent_at_ms: model.dispatch_intent_at.map(|at| at.timestamp_millis()),
        manual_resolved_at_ms: model.manual_resolved_at.map(|at| at.timestamp_millis()),
        raw: model,
    }
}

/// Applies a shared rule's commit or rollback decision to its transaction.
pub(super) async fn finish<T>(
    txn: crate::config::connection::DatabaseTransaction,
    decision: desk_agent_data_store::schedule::session::Finish<T>,
) -> Result<T, ScheduleStoreError> {
    use desk_agent_data_store::schedule::session::Finish;
    match decision {
        Finish::Commit(value) => {
            txn.commit().await?;
            Ok(value)
        }
        Finish::Rollback(value) => Ok(value),
    }
}

/// Applies a shared rule's commit/rollback decision and emits collected wait ends strictly post-commit.
pub(super) async fn finish_with_wait_ends<T>(
    txn: crate::config::connection::DatabaseTransaction,
    decision: desk_agent_data_store::schedule::session::Finish<(
        T,
        desk_diagnose_core::model_observability::permission::PendingWaitEnds,
    )>,
) -> Result<T, ScheduleStoreError> {
    use desk_agent_data_store::schedule::session::Finish;
    match decision {
        Finish::Commit((value, wait_ends)) => {
            txn.commit().await?;
            if !wait_ends.is_empty() {
                wait_ends.submit(
                    desk_diagnose_core::model_observability::tool::now_ms(),
                    crate::model_metrics::runtime::submit,
                );
            }
            Ok(value)
        }
        Finish::Rollback((value, _)) => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn action(db: &crate::config::connection::DatabaseConnection, id: i64, status: &str) {
        use sea_orm::ActiveModelTrait;
        let now = desk_agent_data_store::datetime::utc_now();
        agent_action_item::ActiveModel {
            id: Set(id),
            kind: Set(crate::capability_grant_store::CAPABILITY_WORK_KIND.into()),
            action_request_id: Set(format!("request-{id}")),
            conversation_id: Set("run".into()),
            turn_id: Set("turn".into()),
            tool_call_id: Set(format!("call-{id}")),
            actor_id: Set("1".into()),
            target_device_id: Set("device".into()),
            status: Set(status.into()),
            attempt: Set(1),
            draft_hash: Set("hash".into()),
            policy_revision: Set(1),
            is_side_effecting: Set(true),
            payload_json: Set("{}".into()),
            payload_schema_version: Set(1),
            completion_event_id: Set(format!("event-{id}")),
            completion_delivery_state: Set("pending".into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }

    async fn outbox(
        db: &crate::config::connection::DatabaseConnection,
        dispatch: &str,
        work_id: i64,
        payload_work: i64,
        state: &str,
    ) {
        use crate::capability_grant_store::CapabilityDispatchPayload;
        use crate::entity::agent_capability_dispatch_outbox as outbox_row;
        use desk_agent_protocol::{
            capability_grant::CapabilityRiskTier, capability_provider::CapabilityEffect,
        };
        use sea_orm::ActiveModelTrait;
        let authority = desk_diagnose_core::provider_preflight::ObservedCapabilityAuthority {
            target_session_id: None,
            envelope_ids: vec![],
            provider_id: "provider".into(),
            capability_id: "command".into(),
            tool_name: "tool".into(),
            tool_schema_version: 1,
            effect: CapabilityEffect::ExecuteCommand,
            risk_tier: CapabilityRiskTier::R2,
            canonical_input_sha256: "0".repeat(64),
            resources: vec![],
            operations: vec![],
            export_destinations: vec![],
        };
        let payload = CapabilityDispatchPayload {
            authorization: None,
            observed_authority: authority,
            command_origin: None,
            command_receipt: None,
            command_export: None,
            command_snapshot_roots: Vec::new(),
            dispatch_id: dispatch.into(),
            source: desk_diagnose_core::file_model_input::CallAuthority::Grant("grant".into()),
            window_digest: None,
            reservation_id: "reservation".into(),
            work_id: payload_work,
            call_id: "call".into(),
            generation: 1,
            input_revision: 1,
            input_watermark: 1,
            canonical_input_json: "{}".into(),
            canonical_input_digest_sha256: "0".repeat(64),
            provider_id: "provider".into(),
            capability_id: "command".into(),
            tool_name: "tool".into(),
        };
        let now = desk_agent_data_store::datetime::utc_now();
        outbox_row::ActiveModel {
            dispatch_id: Set(dispatch.into()),
            call_id: Set(format!("call-{dispatch}")),
            work_id: Set(work_id),
            reservation_id: Set(format!("reservation-{dispatch}")),
            generation: Set(1),
            state: Set(state.into()),
            payload_json: Set(serde_json::to_string(&payload).unwrap()),
            payload_schema_version: Set(2),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn manual_resolution_requires_the_matching_unknown_dispatch_record() {
        use crate::capability_grant_store::{
            CAPABILITY_WORK_OUTCOME_UNKNOWN, DISPATCH_OUTBOX_OUTCOME_UNKNOWN,
        };
        use sea_orm::TransactionTrait;
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        for id in [1, 2, 3] {
            action(&db, id, CAPABILITY_WORK_OUTCOME_UNKNOWN).await;
        }
        outbox(&db, "unknown", 1, 1, DISPATCH_OUTBOX_OUTCOME_UNKNOWN).await;
        outbox(&db, "sending", 2, 2, "sending").await;
        outbox(&db, "foreign", 3, 1, DISPATCH_OUTBOX_OUTCOME_UNKNOWN).await;
        let txn = db.begin().await.unwrap();
        let host = SignalScheduleHost;
        let actions = host
            .find_actions(&txn, "run", ActionFilter::default(), false)
            .await
            .unwrap();
        let mut verdicts = Vec::new();
        // Disposing a requested unknown outcome needs its unknown dispatch
        // record; acknowledging needs only the matching record.
        for (index, dispatch, requested) in [
            (0, "unknown", true),
            (1, "sending", false),
            (1, "sending", true),
            (0, "missing", false),
            (2, "foreign", false),
        ] {
            verdicts.push(
                match host
                    .verify_manual_outbox(&txn, &actions[index], dispatch, requested)
                    .await
                {
                    Ok(()) => "ok",
                    Err(ScheduleStoreError::Conflict) => "conflict",
                    Err(_) => "other",
                },
            );
        }
        assert_eq!(verdicts, ["ok", "ok", "conflict", "conflict", "conflict"]);
    }

    #[tokio::test]
    async fn action_lookups_exclude_a_class_in_sql_and_classify_rows() {
        use crate::capability_grant_store::*;
        use sea_orm::TransactionTrait;
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        action(&db, 1, CAPABILITY_WORK_SUCCEEDED).await;
        action(&db, 2, CAPABILITY_WORK_FAILED).await;
        action(&db, 3, "done").await;
        let txn = db.begin().await.unwrap();
        let host = SignalScheduleHost;
        let unsucceeded = host
            .find_actions(
                &txn,
                "run",
                ActionFilter {
                    exclude: Some(ActionClass::Succeeded),
                    ..ActionFilter::default()
                },
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            unsucceeded
                .iter()
                .map(|action| (action.id, action.class))
                .collect::<Vec<_>>(),
            [(2, ActionClass::Failed), (3, ActionClass::LegacyClosed)]
        );
        let first = host
            .find_action(
                &txn,
                "run",
                ActionFilter {
                    exclude: Some(ActionClass::Succeeded),
                    ..ActionFilter::default()
                },
                true,
            )
            .await
            .unwrap()
            .unwrap();
        assert_ne!(first.class, ActionClass::Succeeded);
        assert_eq!(
            host.find_actions(&txn, "other", ActionFilter::default(), false)
                .await
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn every_action_status_maps_to_its_class() {
        use crate::capability_grant_store::*;
        for (status, class) in [
            (CAPABILITY_WORK_SUCCEEDED, ActionClass::Succeeded),
            (CAPABILITY_WORK_FAILED, ActionClass::Failed),
            (CAPABILITY_WORK_SUPERSEDED, ActionClass::Withdrawn),
            (CAPABILITY_WORK_REVOKED, ActionClass::Withdrawn),
            ("done", ActionClass::LegacyClosed),
            ("rejected", ActionClass::LegacyClosed),
            ("expired", ActionClass::LegacyClosed),
            ("cancelled", ActionClass::LegacyClosed),
            (CAPABILITY_WORK_OUTCOME_UNKNOWN, ActionClass::OutcomeUnknown),
            (CAPABILITY_WORK_DISPATCHING, ActionClass::Dispatching),
            (CAPABILITY_WORK_REVIEW_CLOSED, ActionClass::Open),
            (CAPABILITY_WORK_PREPARED, ActionClass::Open),
            (CAPABILITY_WORK_INTENT_RECORDED, ActionClass::Open),
            ("approved", ActionClass::Open),
            ("dispatched", ActionClass::Open),
            ("unknown", ActionClass::Open),
        ] {
            assert_eq!(SignalScheduleHost::action_class(status), class, "{status}");
        }
    }
}
