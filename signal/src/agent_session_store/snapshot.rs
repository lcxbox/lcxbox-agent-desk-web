use super::*;

impl SignalAgentSessionStore {
    #[cfg(test)]
    /// Read the persisted conversation for the browser's recoverable view.
    ///
    /// `seq` is the SQLite row version, so polling clients can ignore stale
    /// snapshots. `active` prevents a client from rendering an in-progress
    /// conversation as settled.
    pub async fn read_snapshot(
        &self,
        conversation_id: &str,
    ) -> Result<Option<SessionSnapshot>, AgentError> {
        let Some(row) = find(&self.db, conversation_id)
            .await
            .map_err(|e| internal(format!("load agent session snapshot: {e}")))?
        else {
            return Ok(None);
        };
        let mut session = PersistedAgentSession::decode_json(&row.state_json)
            .map_err(|e| internal(format!("decode agent session snapshot: {e}")))?;
        if let Some(latest) =
            crate::model_egress_store::SignalModelEgressStore::new(self.db.clone())
                .latest_context(&session.conversation_id)
                .await
                .map_err(|_| internal("model context observation could not be loaded"))?
        {
            let mut latest = latest;
            if let (Some(previous), Some(current)) = (&session.latest_model_context, &mut latest)
                && previous.call_id == current.call_id
            {
                current.stale |= previous.stale;
            }
            session.latest_model_context = latest;
        }
        let active_execution_generation = session
            .execution_state
            .waitable_task()
            .map(|action| action.execution_id.clone());
        let unresolved_action = match session.execution_state.unknown() {
            Some(ExecutionState::OutcomeUnknown { action, .. }) => Some(action.clone()),
            _ => None,
        };
        Ok(Some(SessionSnapshot {
            interactive_message_id: desk_diagnose_core::openui::interactive_id(&session),
            input_reports: Vec::new(),
            steer_target: session.steer_target(),
            steering_members: session
                .steering
                .as_ref()
                .map(|round| round.members.clone())
                .unwrap_or_default(),
            control_revision: session.control_revision,
            main_stopped: session.main_stopped,
            subagents: Default::default(),
            decision_pause: session.decision_pause.clone(),
            file_scope: session.file_scope,
            terminal_error: session.terminal_error,
            temporary_conversation: session.agent_data.as_ref().map(|data| data.temporary),

            context_usage: session
                .context_usage_basis
                .as_ref()
                .and_then(|basis| {
                    basis.usage_with_archive_offset(
                        &session.conversation,
                        session.archived_message_count as usize,
                    )
                })
                .map(|mut usage| {
                    usage.latest_model_call = session.latest_model_context.clone();
                    usage
                }),
            client_conversation_id: session.client_conversation_id,
            session_generation: 1,
            seq: row.version,
            active: session.turn_state.is_active()
                && row
                    .lease_deadline
                    .is_some_and(|deadline| deadline > desk_agent_data_store::datetime::utc_now()),
            request_id: session.current_request_id,
            active_execution_generation,
            unresolved_action,
            latest_input_seq: session.latest_input_seq,
            input_revision: session.input_revision,
            handled_input_seq: session.handled_input_seq,
            last_event_seq: session.last_event_seq,
            scope_snapshot: session.scope_snapshot,
            task_status_projection: session.task_status_projection,
            permission_requests: session.permission_requests,
            permission_decisions: session.permission_decisions,
            visual_evidence: session.visual_evidence,
            messages: session
                .conversation
                .into_iter()
                .filter(|message| {
                    !desk_diagnose_core::permission_resume::is_resume_control_message(message)
                })
                .collect(),
            context_notices: session.context_notices,
            context_attachments: session.context_attachments,
            device_aliases: session.ui_references.native_to_device_alias_map(),
            owner_uploads: session.owner_uploads,
            device_uploads: session.device_uploads,
        }))
    }
}
