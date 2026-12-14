use super::*;

impl SignalAgentSessionStore {
    pub async fn read_snapshot_for_subject(
        &self,
        conversation_id: &str,
        actor_id: &str,
        device_id: &str,
    ) -> Result<Option<SessionSnapshot>, AgentError> {
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(conversation_id))
            .filter(agent_session::Column::ActorId.eq(actor_id))
            .filter(agent_session::Column::DeviceId.eq(device_id))
            .one(&self.db)
            .await
            .map_err(|e| internal(format!("load agent session snapshot: {e}")))?;
        row.map(snapshot_from_row).transpose()
    }

    pub async fn list_ai_agent_sessions(
        &self,
        actor_id: &str,
        device_id: &str,
        limit: u64,
    ) -> Result<Vec<SessionSummary>, AgentError> {
        use sea_orm::ExprTrait;
        let title_limit = crate::config::ConfigConnection::config_read(&self.db)
            .await
            .agent_data_policy
            .conversation_title_max_chars as usize;
        let now = desk_agent_data_store::datetime::utc_now();
        let running_order: Expr =
            Expr::case(Expr::col(agent_session::Column::LeaseDeadline).gt(now), 1)
                .finally(0)
                .into();
        let rows = agent_session::Entity::find()
            .filter(agent_session::Column::ActorId.eq(actor_id))
            .filter(agent_session::Column::DeviceId.eq(device_id))
            .order_by(running_order, sea_orm::Order::Desc)
            .order_by_desc(agent_session::Column::UpdatedAt)
            .limit(limit.saturating_mul(4))
            .filter(
                agent_session::Column::ConversationId.not_in_subquery(
                    crate::entity::agent_subagent::Entity::find()
                        .select_only()
                        .column(crate::entity::agent_subagent::Column::ChildConversationId)
                        .into_query(),
                ),
            )
            .all(&self.db)
            .await
            .map_err(|e| internal(format!("list agent sessions: {e}")))?;

        let mut summaries: Vec<SessionSummary> = rows
            .into_iter()
            .filter_map(|row| {
                if row.conversation_schema_version
                    != Some(i32::from(
                        desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
                    ))
                {
                    let metadata =
                        desk_diagnose_core::session::management::SessionManagementMetadata::decode(
                            &row.state_json,
                        )
                        .ok()?;
                    if !metadata.matches_subject(&row.conversation_id, actor_id, device_id)
                        || metadata.surface != AgentSessionSurface::AiAgent
                        || !metadata.is_main()
                    {
                        return None;
                    }
                    return Some(SessionSummary {
                        title: desk_diagnose_core::conversation_title::display(
                            row.title,
                            metadata.first_question(),
                            title_limit,
                        ),
                        message_count: metadata.message_count(),
                        session_id: row.conversation_id,
                        client_conversation_id: None,
                        created_at: row.created_at.to_rfc3339(),
                        updated_at: row.updated_at.to_rfc3339(),
                        active: metadata.turn_state.is_active()
                            && row.lease_deadline.is_some_and(|deadline| deadline > now),
                    });
                }
                let session = PersistedAgentSession::decode_json(&row.state_json).ok()?;
                if session.conversation_id != row.conversation_id
                    || session.check_subject(actor_id, device_id).is_err()
                    || session.surface != AgentSessionSurface::AiAgent
                    || !session.agent_role.is_main()
                    || session.agent_role.workbench_id().is_some()
                {
                    return None;
                }
                let title = session
                    .conversation
                    .iter()
                    .find(|message| {
                        message.role == desk_diagnose_core::chat::ChatRole::User
                            && !desk_diagnose_core::permission_resume::is_resume_control_message(
                                message,
                            )
                    })
                    .map(|message| message.text.clone());
                Some(SessionSummary {
                    session_id: row.conversation_id,
                    client_conversation_id: session.client_conversation_id,
                    title: desk_diagnose_core::conversation_title::display(
                        row.title,
                        title,
                        title_limit,
                    ),
                    created_at: row.created_at.to_rfc3339(),
                    updated_at: row.updated_at.to_rfc3339(),
                    active: session.turn_state.is_active()
                        && row.lease_deadline.is_some_and(|deadline| deadline > now),
                    message_count: session
                        .conversation
                        .iter()
                        .filter(|message| {
                            !desk_diagnose_core::permission_resume::is_resume_control_message(
                                message,
                            )
                        })
                        .count(),
                })
            })
            .collect();
        summaries.sort_by(|left, right| {
            right
                .active
                .cmp(&left.active)
                .then_with(|| right.updated_at.cmp(&left.updated_at))
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        summaries.truncate(limit as usize);
        Ok(summaries)
    }
}
