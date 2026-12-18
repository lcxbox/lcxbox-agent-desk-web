use super::*;

impl SignalAgentSessionStore {
    #[cfg(test)]
    /// Append a host execution result without taking over an active model turn.
    /// The task publisher retries `Busy`; `AlreadyPresent` makes crash replay
    /// idempotent through the stable event id.
    #[allow(clippy::too_many_arguments)]
    pub async fn deliver_completion(
        &self,
        conversation_id: &str,
        work_id: i64,
        event_id: &str,
        execution_id: &str,
        tool_call_id: &str,
        background_task_id: &str,
        result_text: &str,
        now: &str,
    ) -> Result<EventAppend, AgentError> {
        self.deliver_work_completion(
            conversation_id,
            work_id,
            WorkKind::AgentExec,
            event_id,
            execution_id,
            tool_call_id,
            background_task_id,
            result_text,
            now,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn deliver_work_completion(
        &self,
        conversation_id: &str,
        work_id: i64,
        work_kind: WorkKind,
        event_id: &str,
        execution_id: &str,
        tool_call_id: &str,
        background_task_id: &str,
        result_text: &str,
        now: &str,
    ) -> Result<EventAppend, AgentError> {
        self.deliver_work_completion_with_envelope(
            conversation_id,
            work_id,
            work_kind,
            event_id,
            execution_id,
            tool_call_id,
            background_task_id,
            result_text,
            None,
            desk_diagnose_core::seam::ToolOutputFormat::Text,
            Default::default(),
            None,
            now,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn deliver_work_completion_with_envelope(
        &self,
        conversation_id: &str,
        work_id: i64,
        work_kind: WorkKind,
        event_id: &str,
        execution_id: &str,
        tool_call_id: &str,
        background_task_id: &str,
        result_text: &str,
        result_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
        result_format: desk_diagnose_core::seam::ToolOutputFormat,
        metadata: desk_diagnose_core::seam::ToolDelivery,
        input: Option<CompletionInput>,
        now: &str,
    ) -> Result<EventAppend, AgentError> {
        let now_dt = now_from(now);
        for _ in 0..CLAIM_ATTEMPTS {
            let Some(row) = find(&self.db, conversation_id)
                .await
                .map_err(|e| internal(format!("load completion session: {e}")))?
            else {
                return Ok(EventAppend::AlreadyPresent);
            };
            let mut session = PersistedAgentSession::decode_json(&row.state_json)
                .map_err(|e| internal(format!("decode completion session: {e}")))?;
            session.version = row.version;
            // A result already at its call, or at a stop of its task, with its
            // original bytes and receipt label is delivered: acknowledge it
            // without a turn, even for a scheduled task.
            match desk_agent_data_store::main_request::delivery::delivered(
                &session,
                event_id,
                tool_call_id,
                background_task_id,
                result_text,
                result_envelope.as_ref(),
            ) {
                desk_agent_data_store::main_request::delivery::Delivered::Yes => {
                    return Ok(EventAppend::AlreadyPresent);
                }
                // The event is already in the conversation under other bytes:
                // a stale snapshot of a task that settled differently.
                desk_agent_data_store::main_request::delivery::Delivered::Conflict => {
                    log::warn!(
                        "[agent-session] completion {event_id} is present with other bytes or position"
                    );
                    return Ok(EventAppend::AlreadyPresent);
                }
                desk_agent_data_store::main_request::delivery::Delivered::No => {}
            }
            // Task reconciliation owns both the session and occurrence, even
            // after settlement; a late result cannot create an ordinary AI turn.
            if session.trigger_origin == desk_diagnose_core::session::TriggerOrigin::ScheduledTask {
                return Ok(EventAppend::Busy);
            }
            if session.trigger_origin
                == desk_diagnose_core::session::TriggerOrigin::ScheduledContinuation
                && work_kind == WorkKind::AgentExec
            {
                // A publisher can hold a pending snapshot across schedule
                // settlement. Recheck consumption after reading the session.
                let task = agent_exec_task::Entity::find_by_id(work_id)
                    .filter(agent_exec_task::Column::ConversationId.eq(conversation_id))
                    .filter(agent_exec_task::Column::ExecutionGeneration.eq(execution_id))
                    .filter(agent_exec_task::Column::ToolCallId.eq(tool_call_id))
                    .filter(agent_exec_task::Column::EventId.eq(event_id))
                    .one(&self.db)
                    .await
                    .map_err(|_| internal("reload scheduled command delivery failed"))?;
                let Some(task) = task else {
                    return Ok(EventAppend::Busy);
                };
                if task.delivery_state == crate::agent_exec_store::DELIVERY_CONSUMED {
                    return Ok(EventAppend::AlreadyPresent);
                }
            }
            use desk_agent_data_store::main_request::delivery::{self, CompletionDelivery};
            let lease_live = row
                .lease_deadline
                .is_some_and(|deadline| deadline >= now_dt);
            let scheduled_turn = matches!(
                session.trigger_origin,
                desk_diagnose_core::session::TriggerOrigin::ScheduledContinuation
                    | desk_diagnose_core::session::TriggerOrigin::ScheduledTask
            );
            let decision = delivery::decide(
                &session,
                input.as_ref().map(|input| input.origin(work_kind)),
                lease_live || scheduled_turn,
            );
            match decision {
                CompletionDelivery::Busy => return Ok(EventAppend::Busy),
                CompletionDelivery::Archive => {
                    let action = desk_diagnose_core::session::ActionIdentity::new(
                        work_id,
                        background_task_id,
                        execution_id,
                        work_kind,
                    );
                    if !session.execution_state.contains(&action) {
                        return Ok(EventAppend::AlreadyPresent);
                    }
                    session.execution_state.remove(&action);
                }
                CompletionDelivery::Write | CompletionDelivery::WriteAndContinue => {
                    // The delivered check ran first, so a refusal here is an
                    // identity conflict or a missing unknown placeholder: the
                    // result stays pending for reconciliation.
                    if !session.apply_completion_with_envelope(
                        event_id,
                        execution_id,
                        tool_call_id,
                        background_task_id,
                        result_text,
                        result_envelope.clone(),
                        result_format,
                        metadata,
                        now,
                    ) {
                        return Err(internal("completion has no valid conversation destination"));
                    }
                }
            }
            // With automatic follow-up off the result is only written.
            if decision == CompletionDelivery::WriteAndContinue
                && crate::automation_policy::auto_trigger_enabled(&self.db).await
            {
                // A subagent's continuation follows the turn that dispatched
                // the command; every other trigger joins the current chain.
                let chain_id = match &input {
                    Some(CompletionInput::Command { turn_id, .. })
                        if !session.agent_role.is_main() =>
                    {
                        turn_id.clone()
                    }
                    _ => session.chain_id.clone(),
                };
                session.add_pending_auto_trigger(PendingAutoTrigger {
                    work_id,
                    kind: work_kind,
                    execution_id: execution_id.to_string(),
                    tool_call_id: tool_call_id.to_string(),
                    event_id: event_id.to_string(),
                    chain_id,
                    since: now.to_string(),
                    binding: desk_diagnose_core::session::TriggerBinding::for_session(
                        &session, work_kind,
                    ),
                });
            }
            let new_version = row.version + 1;
            session.version = new_version;
            let projection = super::AgentSessionProjection::from_session(&session);
            let state_json = session
                .encode_json_for_storage()
                .map_err(|e| internal(format!("encode completion session: {e}")))?;
            let result = super::apply_projection_to_update(
                agent_session::Entity::update_many()
                    .col_expr(agent_session::Column::StateJson, Expr::value(state_json))
                    .col_expr(agent_session::Column::Version, Expr::value(new_version))
                    .col_expr(agent_session::Column::UpdatedAt, Expr::value(now_dt))
                    .filter(agent_session::Column::Id.eq(row.id))
                    .filter(agent_session::Column::Version.eq(row.version)),
                &projection,
            )
            .exec(&self.db)
            .await
            .map_err(|e| internal(format!("save completion session: {e}")))?;
            if result.rows_affected == 1 {
                return Ok(EventAppend::Appended);
            }
        }
        Ok(EventAppend::Busy)
    }

    /// Load a session only while a particular completion is still waiting for an
    /// automatic model follow-up. The completion publisher keeps its durable task
    /// delivery pending until this entry is drained by a reacting turn.
    pub async fn pending_auto_trigger(
        &self,
        conversation_id: &str,
        event_id: &str,
    ) -> Result<Option<PersistedAgentSession>, AgentError> {
        let Some(row) = find(&self.db, conversation_id)
            .await
            .map_err(|e| internal(format!("load pending auto-follow-up: {e}")))?
        else {
            return Ok(None);
        };
        let mut session = PersistedAgentSession::decode_json(&row.state_json)
            .map_err(|e| internal(format!("decode pending auto-follow-up: {e}")))?;
        session.version = row.version;
        Ok(session
            .pending_auto_triggers
            .iter()
            .any(|pending| pending.event_id == event_id)
            .then_some(session))
    }

    /// Remove one pending automatic follow-up under the session version CAS.
    /// Active turns retain ownership; the publisher retries after they settle.
    /// With `limit`, a follow-up dropped because its chain spent that many
    /// automatic turns also tells the owner, unless a goal still drives the work.
    pub async fn prune_auto_trigger(
        &self,
        conversation_id: &str,
        event_id: &str,
        now: &str,
        limit: Option<u32>,
    ) -> Result<EventAppend, AgentError> {
        let now_dt = now_from(now);
        for _ in 0..CLAIM_ATTEMPTS {
            let Some(row) = find(&self.db, conversation_id)
                .await
                .map_err(|e| internal(format!("load auto-follow-up prune: {e}")))?
            else {
                return Ok(EventAppend::AlreadyPresent);
            };
            let mut session = PersistedAgentSession::decode_json(&row.state_json)
                .map_err(|e| internal(format!("decode auto-follow-up prune: {e}")))?;
            session.version = row.version;
            if session.turn_state.is_active()
                && row
                    .lease_deadline
                    .is_some_and(|deadline| deadline >= now_dt)
            {
                return Ok(EventAppend::Busy);
            }
            let chain = session
                .pending_auto_triggers
                .iter()
                .find(|pending| pending.event_id == event_id)
                .map(|pending| pending.chain_id.clone());
            if !session.remove_pending_auto_trigger(event_id) {
                return Ok(EventAppend::AlreadyPresent);
            }
            let mut notified = false;
            if let (Some(limit), Some(chain)) = (limit, chain)
                && session.automation_limit_reached(&chain, limit)
                && crate::agent_goal_store::load_for_subject(
                    &self.db,
                    &session.conversation_id,
                    &session.actor_id,
                    &session.device_id,
                )
                .await
                .map_err(|e| internal(format!("load goal for follow-up limit: {e}")))?
                .is_none()
            {
                notified = session.record_automation_limit(event_id, now.to_owned());
            }
            let new_version = row.version + 1;
            session.version = new_version;
            let projection = super::AgentSessionProjection::from_session(&session);
            let state_json = session
                .encode_json_for_storage()
                .map_err(|e| internal(format!("encode auto-follow-up prune: {e}")))?;
            let result = super::apply_projection_to_update(
                agent_session::Entity::update_many()
                    .col_expr(agent_session::Column::StateJson, Expr::value(state_json))
                    .col_expr(agent_session::Column::Version, Expr::value(new_version))
                    .col_expr(agent_session::Column::UpdatedAt, Expr::value(now_dt))
                    .filter(agent_session::Column::Id.eq(row.id))
                    .filter(agent_session::Column::Version.eq(row.version)),
                &projection,
            )
            .exec(&self.db)
            .await
            .map_err(|e| internal(format!("save auto-follow-up prune: {e}")))?;
            if result.rows_affected == 1 {
                if notified {
                    log::info!(
                        "[auto-follow-up] chain limit reached conversation={conversation_id} event={event_id} limit={}",
                        limit.unwrap_or_default()
                    );
                }
                return Ok(EventAppend::Appended);
            }
        }
        Ok(EventAppend::Busy)
    }

    /// Move a stranded running task to the core's recoverable unknown state.
    /// `service` is the task row's background run mode.
    pub async fn mark_execution_unknown(
        &self,
        conversation_id: &str,
        execution_id: &str,
        tool_call_id: &str,
        service: bool,
        now: &str,
    ) -> Result<EventAppend, AgentError> {
        let now_dt = now_from(now);
        for _ in 0..CLAIM_ATTEMPTS {
            let Some(row) = find(&self.db, conversation_id)
                .await
                .map_err(|e| internal(format!("load unknown execution session: {e}")))?
            else {
                return Ok(EventAppend::AlreadyPresent);
            };
            let mut session = PersistedAgentSession::decode_json(&row.state_json)
                .map_err(|e| internal(format!("decode unknown execution session: {e}")))?;
            session.version = row.version;
            let turn_owned = matches!(
                session.trigger_origin,
                desk_diagnose_core::session::TriggerOrigin::ScheduledContinuation
                    | desk_diagnose_core::session::TriggerOrigin::ScheduledTask
            ) || row
                .lease_deadline
                .is_some_and(|deadline| deadline >= now_dt);
            if desk_agent_data_store::main_request::delivery::holds_back_unknown(
                &session, turn_owned, service,
            ) {
                return Ok(EventAppend::Busy);
            }
            if !session.mark_execution_unknown(execution_id, tool_call_id, now) {
                return Ok(EventAppend::AlreadyPresent);
            }
            let new_version = row.version + 1;
            session.version = new_version;
            let projection = super::AgentSessionProjection::from_session(&session);
            let state_json = session
                .encode_json_for_storage()
                .map_err(|e| internal(format!("encode unknown execution session: {e}")))?;
            let result = super::apply_projection_to_update(
                agent_session::Entity::update_many()
                    .col_expr(agent_session::Column::StateJson, Expr::value(state_json))
                    .col_expr(agent_session::Column::Version, Expr::value(new_version))
                    .col_expr(agent_session::Column::UpdatedAt, Expr::value(now_dt))
                    .filter(agent_session::Column::Id.eq(row.id))
                    .filter(agent_session::Column::Version.eq(row.version)),
                &projection,
            )
            .exec(&self.db)
            .await
            .map_err(|e| internal(format!("save unknown execution session: {e}")))?;
            if result.rows_affected == 1 {
                return Ok(EventAppend::Appended);
            }
        }
        Ok(EventAppend::Busy)
    }
}
