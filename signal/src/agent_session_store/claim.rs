//! Compare-and-swap attempts for existing and newly created conversations.
use super::*;
use desk_diagnose_core::session::TriggerOrigin;

impl SignalAgentSessionStore {
    /// A publisher can be between writing a result and acknowledging its
    /// delivery. Settle only the events retired by the failed first claim,
    /// in the same transaction as the conversation and request.
    pub(crate) async fn settle_owner_turn_completions(
        txn: &crate::config::connection::DatabaseTransaction,
        session: &PersistedAgentSession,
        prior: &[PendingAutoTrigger],
    ) -> Result<(), AgentError> {
        use crate::agent_exec_store::{DELIVERY_CONSUMED, DELIVERY_PENDING, DELIVERY_PUBLISHED};
        use crate::entity::agent_action_item;
        if prior.len() == session.pending_auto_triggers.len() {
            return Ok(());
        }
        let kept: std::collections::HashSet<_> = session
            .pending_auto_triggers
            .iter()
            .map(|pending| &pending.event_id)
            .collect();
        let mut commands = Vec::new();
        let mut actions = Vec::new();
        for pending in prior {
            if kept.contains(&pending.event_id) {
                continue;
            }
            if pending.kind == WorkKind::AgentExec {
                commands.push(pending.event_id.as_str());
            } else {
                actions.push(pending.event_id.as_str());
            }
        }
        if !commands.is_empty() {
            use agent_exec_task::Column;
            agent_exec_task::Entity::update_many()
                .col_expr(Column::DeliveryState, Expr::value(DELIVERY_CONSUMED))
                .filter(Column::ConversationId.eq(&session.conversation_id))
                .filter(Column::EventId.is_in(commands))
                .filter(Column::DeliveryState.is_in([DELIVERY_PENDING, DELIVERY_PUBLISHED]))
                .exec(txn)
                .await
                .map_err(|error| internal(format!("settle command deliveries: {error}")))?;
        }
        if !actions.is_empty() {
            use agent_action_item::Column;
            agent_action_item::Entity::update_many()
                .col_expr(
                    Column::CompletionDeliveryState,
                    Expr::value(DELIVERY_CONSUMED),
                )
                .filter(Column::ConversationId.eq(&session.conversation_id))
                .filter(Column::ActorId.eq(&session.actor_id))
                .filter(Column::CompletionEventId.is_in(actions))
                .filter(
                    Column::CompletionDeliveryState.is_in([DELIVERY_PENDING, DELIVERY_PUBLISHED]),
                )
                .exec(txn)
                .await
                .map_err(|error| internal(format!("settle action deliveries: {error}")))?;
        }
        Ok(())
    }

    pub(super) async fn claim_existing(
        &self,
        row: agent_session::Model,
        params: &ClaimTurnParams,
        now: sea_orm::prelude::DateTimeUtc,
    ) -> Result<Option<Box<PersistedAgentSession>>, ClaimError> {
        if matches!(
            params.trigger_origin,
            TriggerOrigin::WorkCompletion { .. } | TriggerOrigin::WorkContinuation
        ) && crate::agent_goal_store::load_latest_for_subject(
            &self.db,
            &params.conversation_id,
            &params.actor_id,
            &params.device_id,
        )
        .await
        .map_err(|e| ClaimError::Backend(internal(format!("load goal for completion: {e}"))))?
        .is_some_and(|goal| !goal.state.is_terminal())
        {
            // Goal continuations own background results. Every goal
            // transition also changes the session version, so the
            // session CAS below closes the read/claim race.
            return Err(ClaimError::Busy);
        }
        let mut session =
            PersistedAgentSession::decode_boxed_json(&row.state_json).map_err(|e| {
                ClaimError::Backend(internal(format!("decode agent session state: {e}")))
            })?;
        session.version = row.version;
        session
            .check_subject(&params.actor_id, &params.device_id)
            .map_err(ClaimError::Subject)?;
        session
            .check_surface(self.surface)
            .map_err(ClaimError::Subject)?;
        session
            .validate_request_origin(params.trigger_origin)
            .map_err(|error| ClaimError::Backend(internal(error)))?;
        if matches!(
            params.trigger_origin,
            TriggerOrigin::WorkCompletion { .. }
                | TriggerOrigin::WorkContinuation
                | TriggerOrigin::ExecCompletion
        ) && desk_agent_data_store::main_request::awaiting_owner_turn(&session)
        {
            return Err(ClaimError::Busy);
        }
        let personal_continuation =
            params.trigger_origin == TriggerOrigin::WorkContinuation && params.device_id.is_empty();
        if !personal_continuation
            && let Some(event_id) = &self.work_event
            && !session
                .pending_auto_triggers
                .iter()
                .any(|pending| &pending.event_id == event_id && pending.is_current(&session))
        {
            return Err(ClaimError::Busy);
        }
        if session.agent_role.workbench_id().is_some()
            && params.trigger_origin.is_request_input()
            && (session.agent_role.workbench_request_id().is_none()
                || session.agent_role.workbench_request_id()
                    != self.queued_input.as_ref().map(|(id, _)| id.as_str()))
        {
            return Err(ClaimError::Backend(internal(
                "workbench claim source changed",
            )));
        }
        if self.surface == AgentSessionSurface::AiAgent
            && params.device_id.is_empty()
            && (!session.has_admitted_personal_input()
                || self.expected_input_revision != Some(session.input_revision))
        {
            return Err(ClaimError::Backend(internal(
                "targetless turn requires its admitted input revision",
            )));
        }
        if self
            .expected_input_revision
            .is_some_and(|revision| revision != session.input_revision)
        {
            return Err(ClaimError::Backend(internal(
                "prepared input was superseded before the turn claim",
            )));
        }
        if self.queued_input.is_some() && session.main_stopped {
            return Err(ClaimError::Busy);
        }
        // A paused turn resumes only through its decision.
        if session.decision_pause.is_some() && self.decision_resume.is_none() {
            return Err(ClaimError::Busy);
        }
        if let Some((kind, request_id)) = &self.decision_resume {
            desk_diagnose_core::agent_policy::validate_decision_resume_claim(
                &session,
                params,
                *kind,
                request_id,
                self.expected_input_revision.ok_or(ClaimError::Busy)?,
            )
            .map_err(|_| ClaimError::Busy)?;
        } else if personal_continuation
            && let (Some(event_id), Some(revision)) =
                (&self.work_event, self.expected_input_revision)
        {
            desk_diagnose_core::agent_policy::validate_personal_work_claim(
                &session, params, revision, event_id,
            )
            .map_err(|_| ClaimError::Busy)?;
        } else {
            desk_diagnose_core::agent_policy::validate_claim(
                self.surface,
                Some(session.policy_revision),
                params,
            )
            .map_err(ClaimError::Backend)?;
        }
        session.adopt_client_metadata(self.client_conversation_id.as_deref(), self.surface);
        self.reconcile_context_selection(&mut session)
            .map_err(ClaimError::Backend)?;

        let mut pending_wait_ends = if session.turn_state.is_active() {
            let lease_live = row.lease_deadline.is_some_and(|d| d >= now);
            if lease_live {
                return Err(ClaimError::Busy);
            }
            if session.can_settle_committed_final_answer_on_recovery() {
                let protection = session.context_protection_set();
                let _ =
                    desk_diagnose_core::conversation_attachment::model_read::release_session_reads(
                        &mut session,
                        &protection,
                    );
                desk_diagnose_core::image_input::strip_session_images(&mut session.conversation);
                desk_diagnose_core::visual_evidence::strip_previews(&mut session.visual_evidence);
                session.terminal_error = None;
                session.finish_turn(TurnState::Idle, &params.now);
                desk_diagnose_core::model_observability::permission::PendingWaitEnds::default()
            } else {
                recover_dangling_calls(&self.db, &mut session, &params.now)
                    .await
                    .map_err(ClaimError::Backend)?
            }
        } else {
            desk_diagnose_core::model_observability::permission::PendingWaitEnds::default()
        };
        let pre_begin_turn =
            desk_diagnose_core::model_observability::permission::PendingWaitEnds::snapshot_from_markers(
                &session,
            );
        let closed_in_begin_turn = match session.begin_turn(
            params.turn_id.clone(),
            params.request_id.clone(),
            params.connection_id.clone(),
            params.policy_revision,
            params.current_pdp_scope.clone(),
            params.now.clone(),
        ) {
            Ok(closed) => closed,
            Err(TurnClaimError::Busy) => return Err(ClaimError::Busy),
        };
        pending_wait_ends.extend(pre_begin_turn.retain_closed(&closed_in_begin_turn));
        session.adopt_trigger(params.trigger_origin, &params.turn_id);
        if self.decision_resume.is_some() {
            desk_diagnose_core::owner_question::claim_resume(&mut session);
        }
        if let Some((_, message_id)) = &self.queued_input {
            if !params.trigger_origin.is_request_input()
                || self.expected_input_revision != Some(session.input_revision)
            {
                return Err(ClaimError::Busy);
            }
            if let Some(input) = session.desktop.as_ref() {
                let guard = self
                    .desktop_guard
                    .as_ref()
                    .ok_or_else(|| ClaimError::Backend(internal("missing desktop origin")))?;
                crate::desktop_assistance::global_desktop_assistance()
                    .claim_input(guard, input)
                    .map_err(|e| ClaimError::Backend(e.into_agent_error()))?;
            }
            let message = session
                .conversation
                .iter_mut()
                .find(|message| {
                    message.message_id == *message_id
                        && message.role == desk_diagnose_core::chat::ChatRole::User
                })
                .ok_or(ClaimError::Busy)?;
            if message.turn_id.is_some() {
                return Err(ClaimError::Busy);
            }
            message.turn_id = Some(params.turn_id.clone());
            session
                .bind_adjustments(&params.turn_id)
                .map_err(|_| ClaimError::Busy)?;
        }
        let old_version = row.version;
        let new_version = old_version + 1;
        session.version = new_version;
        let projection = super::AgentSessionProjection::from_session(&session);
        let state_json = session.encode_json_for_storage().map_err(|e| {
            ClaimError::Backend(internal(format!("encode agent session state: {e}")))
        })?;
        let update = super::apply_projection_to_update(
            agent_session::Entity::update_many()
                .col_expr(agent_session::Column::StateJson, Expr::value(state_json))
                .col_expr(agent_session::Column::Version, Expr::value(new_version))
                .col_expr(
                    agent_session::Column::LeaseToken,
                    Expr::value(session.lease_token as i64),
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
                .filter(agent_session::Column::Version.eq(old_version)),
            &projection,
        );
        let result = if let Some((request_id, message_id)) = &self.queued_input {
            let txn = crate::db::begin_write(&self.db, agent_session::Entity)
                .await
                .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
            crate::issue_connections::check_work_on(
                &txn,
                &session,
                false,
                jiff::Timestamp::now().as_millisecond(),
            )
            .await
            .map_err(|error| ClaimError::Backend(error.into_agent_error()))?;
            if let Some(workbench_id) = session.agent_role.workbench_id()
                && !crate::agent_run_event_store::main_requests::claim_workbench_on(
                    &txn,
                    &session.actor_id,
                    workbench_id,
                    request_id,
                    now.timestamp_millis(),
                )
                .await
                .map_err(ClaimError::Backend)?
            {
                return Err(ClaimError::Busy);
            }
            let result = update
                .exec(&txn)
                .await
                .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
            if result.rows_affected == 1
                && !desk_agent_data_store::main_request::mark_claimed(
                    &txn,
                    request_id,
                    &session,
                    message_id,
                    now.timestamp_millis(),
                )
                .await
                .map_err(|error| ClaimError::Backend(error.into_agent_error()))?
            {
                return Err(ClaimError::Busy);
            }
            if result.rows_affected == 1 {
                desk_agent_data_store::snapshot_input::claim(&txn, &session, message_id)
                    .await
                    .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
                if let Some(identity) = session.agent_role.subagent() {
                    desk_agent_data_store::agent_view_clock::bump_on(
                        &txn,
                        &identity.root_conversation_id,
                    )
                    .await
                    .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
                }
            }
            txn.commit()
                .await
                .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
            result
        } else if let Some((kind, request_id)) = &self.decision_resume {
            // The resume record leaves `pending` exactly once.
            let txn = crate::db::begin_write(&self.db, agent_session::Entity)
                .await
                .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
            // A child resumes only while its task source still admits it.
            if session.agent_role.subagent().is_some()
                && !crate::agent_subagent_store::check_child_action_on(&txn, &session)
                    .await
                    .map_err(|error| ClaimError::Backend(internal(error.to_string())))?
            {
                return Err(ClaimError::Busy);
            }
            let record = desk_agent_data_store::decision_resume::find_on(&txn, *kind, request_id)
                .await
                .map_err(|error| ClaimError::Backend(internal(format!("{error:?}"))))?
                .filter(|record| record.conversation_id == session.conversation_id)
                .ok_or(ClaimError::Busy)?;
            if !desk_agent_data_store::decision_resume::transition_on(
                &txn,
                record.id,
                desk_agent_data_store::decision_resume::PENDING,
                desk_agent_data_store::decision_resume::STARTED,
                now.timestamp_millis(),
            )
            .await
            .map_err(|error| ClaimError::Backend(internal(format!("{error:?}"))))?
            {
                return Err(ClaimError::Busy);
            }
            let result = update
                .exec(&txn)
                .await
                .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
            if result.rows_affected != 1 {
                return Err(ClaimError::Busy);
            }
            if result.rows_affected == 1 {
                desk_agent_data_store::snapshot_input::claim(&txn, &session, request_id)
                    .await
                    .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
                if let Some(identity) = session.agent_role.subagent() {
                    desk_agent_data_store::agent_view_clock::bump_on(
                        &txn,
                        &identity.root_conversation_id,
                    )
                    .await
                    .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
                }
            }
            txn.commit()
                .await
                .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
            result
        } else if personal_continuation && let Some(event_id) = &self.work_event {
            desk_diagnose_core::future::phase(|| {
                self.claim_continuation(update, &row, &session, event_id, now)
            })
            .await?
        } else {
            let txn = crate::db::begin_write(&self.db, agent_session::Entity)
                .await
                .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
            let result = update
                .exec(&txn)
                .await
                .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
            if result.rows_affected == 1 {
                let event = self
                    .work_event
                    .as_deref()
                    .or(params.request_id.as_deref())
                    .unwrap_or(&params.turn_id);
                desk_agent_data_store::snapshot_input::claim(&txn, &session, event)
                    .await
                    .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
                if let Some(identity) = session.agent_role.subagent() {
                    desk_agent_data_store::agent_view_clock::bump_on(
                        &txn,
                        &identity.root_conversation_id,
                    )
                    .await
                    .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
                }
            }
            txn.commit()
                .await
                .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
            result
        };
        if result.rows_affected == 1 {
            if !pending_wait_ends.is_empty() {
                pending_wait_ends.submit(
                    desk_diagnose_core::model_observability::tool::now_ms(),
                    crate::model_metrics::runtime::submit,
                );
            }
            return Ok(Some(session));
        }
        Ok(None)
    }

    /// Applies a command continuation's claim. The device roster changes
    /// without advancing this session, so the device's membership is checked
    /// in the same write transaction as the claim. `update` is the claim's
    /// CAS on `row`; `session` is the prepared claimed state.
    async fn claim_continuation(
        &self,
        update: sea_orm::UpdateMany<agent_session::Entity>,
        row: &agent_session::Model,
        session: &PersistedAgentSession,
        event_id: &str,
        now: sea_orm::prelude::DateTimeUtc,
    ) -> Result<sea_orm::UpdateResult, ClaimError> {
        let txn = crate::db::begin_write(&self.db, agent_session::Entity)
            .await
            .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
        if !self
            .continuation_device_current(&txn, session, event_id)
            .await?
        {
            // Only this event is retired; its result stays in the
            // conversation and the owner's next input may start.
            let mut stored = PersistedAgentSession::decode_boxed_json(&row.state_json)
                .map_err(|e| ClaimError::Backend(internal(format!("decode claim: {e}"))))?;
            if stored.remove_pending_auto_trigger(event_id) {
                stored.version = row.version + 1;
                let projection = super::AgentSessionProjection::from_session(&stored);
                let state_json = stored.encode_json_for_storage().map_err(|e| {
                    ClaimError::Backend(internal(format!("encode claim prune: {e}")))
                })?;
                super::apply_projection_to_update(
                    agent_session::Entity::update_many()
                        .col_expr(agent_session::Column::StateJson, Expr::value(state_json))
                        .col_expr(agent_session::Column::Version, Expr::value(row.version + 1))
                        .col_expr(agent_session::Column::UpdatedAt, Expr::value(now))
                        .filter(agent_session::Column::Id.eq(row.id))
                        .filter(agent_session::Column::Version.eq(row.version)),
                    &projection,
                )
                .exec(&txn)
                .await
                .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
                txn.commit()
                    .await
                    .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
            }
            return Err(ClaimError::Busy);
        }
        let result = update
            .exec(&txn)
            .await
            .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
        if result.rows_affected == 1 {
            desk_agent_data_store::snapshot_input::claim(&txn, session, event_id)
                .await
                .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
        }
        txn.commit()
            .await
            .map_err(|error| ClaimError::Backend(internal(error.to_string())))?;
        Ok(result)
    }

    /// Whether the device of a command continuation's event is still a
    /// current member of the conversation's devices. A storage error stays
    /// retryable.
    async fn continuation_device_current(
        &self,
        txn: &impl sea_orm::ConnectionTrait,
        session: &PersistedAgentSession,
        event_id: &str,
    ) -> Result<bool, ClaimError> {
        let pending = session
            .pending_auto_triggers
            .iter()
            .find(|pending| pending.event_id == event_id)
            .ok_or(ClaimError::Busy)?;
        let task = agent_exec_task::Entity::find()
            .filter(agent_exec_task::Column::ExecutionGeneration.eq(&pending.execution_id))
            .filter(agent_exec_task::Column::ConversationId.eq(&session.conversation_id))
            .one(txn)
            .await
            .map_err(|error| ClaimError::Backend(internal(error.to_string())))?
            .ok_or(ClaimError::Busy)?;
        desk_agent_data_store::device_roster::permits_current_target(
            txn,
            session,
            &task.target_device_id,
        )
        .await
        .map_err(|error| ClaimError::Backend(error.into_agent_error()))
    }

    pub(super) async fn claim_new(
        &self,
        params: &ClaimTurnParams,
        now: sea_orm::prelude::DateTimeUtc,
    ) -> Result<Option<Box<PersistedAgentSession>>, ClaimError> {
        if self.work_event.is_some() {
            return Err(ClaimError::Busy);
        }
        desk_diagnose_core::agent_policy::validate_claim(self.surface, None, params)
            .map_err(ClaimError::Backend)?;
        if self.expected_input_revision.is_some()
            || (self.surface == AgentSessionSurface::AiAgent && params.device_id.is_empty())
        {
            return Err(ClaimError::Backend(internal(
                "prepared input session is missing",
            )));
        }
        let mut session = Box::new(PersistedAgentSession::new(
            params.conversation_id.clone(),
            params.actor_id.clone(),
            params.device_id.clone(),
            params.policy_revision,
            params.current_pdp_scope.clone(),
            params.now.clone(),
        ));
        session.adopt_client_metadata(self.client_conversation_id.as_deref(), self.surface);
        self.reconcile_context_selection(&mut session)
            .map_err(ClaimError::Backend)?;
        let _ = session.begin_turn(
            params.turn_id.clone(),
            params.request_id.clone(),
            params.connection_id.clone(),
            params.policy_revision,
            params.current_pdp_scope.clone(),
            params.now.clone(),
        );
        session.adopt_trigger(params.trigger_origin, &params.turn_id);
        let state_json = session.encode_json_for_storage().map_err(|e| {
            ClaimError::Backend(internal(format!("encode agent session state: {e}")))
        })?;
        let txn = crate::db::begin_write(&self.db, agent_session::Entity)
            .await
            .map_err(|error| {
                ClaimError::Backend(internal(format!("create conversation: {error}")))
            })?;
        if crate::agent_subagent_store::deleted_on(&txn, &params.conversation_id)
            .await
            .map_err(|_| ClaimError::Backend(internal("conversation deletion state unavailable")))?
        {
            return Err(ClaimError::Backend(internal("conversation was deleted")));
        }
        let projection = super::AgentSessionProjection::from_session(&session);
        let mut active = agent_session::ActiveModel {
            conversation_id: Set(session.conversation_id.clone()),
            actor_id: Set(session.actor_id.clone()),
            device_id: Set(session.device_id.clone()),
            conversation_schema_version: Set(Some(i32::from(
                desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
            ))),
            state_json: Set(state_json),
            version: Set(0),
            lease_token: Set(session.lease_token as i64),
            lease_deadline: Set(Some(
                now + desk_agent_data_store::datetime::database_interval(
                    jiff::SignedDuration::from_secs(LEASE_TTL_SECS),
                ),
            )),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        super::apply_projection_to_active(&mut active, &projection);
        let inserted = active.insert(&txn).await;
        let inserted = match inserted {
            Ok(value) => {
                desk_agent_data_store::snapshot_input::claim(
                    &txn,
                    &session,
                    params.request_id.as_deref().unwrap_or(&params.turn_id),
                )
                .await
                .map_err(|e| ClaimError::Backend(internal(e.to_string())))?;
                txn.commit().await.map_err(|error| {
                    ClaimError::Backend(internal(format!("create conversation: {error}")))
                })?;
                Ok(value)
            }
            Err(error) => {
                txn.rollback().await.map_err(|rollback| {
                    ClaimError::Backend(internal(format!("create conversation: {rollback}")))
                })?;
                Err(error)
            }
        };
        match inserted {
            Ok(_) => Ok(Some(session)),
            Err(_)
                if find(&self.db, &params.conversation_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some() =>
            {
                Ok(None)
            }
            Err(e) => Err(ClaimError::Backend(internal(format!(
                "create agent session: {e}"
            )))),
        }
    }
}
