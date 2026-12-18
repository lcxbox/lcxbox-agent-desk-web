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
            .one(&self.db.read())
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
        use desk_agent_data_store::session_projection::{
            ACTIVE_TURN_STATES, MAX_PROJECTED_FIRST_QUESTION_CHARS, is_active_turn_state,
        };
        use sea_orm::{Condition, ExprTrait};
        if limit == 0 {
            return Ok(Vec::new());
        }
        let read_db = self.db.read();
        let title_limit = crate::config::ConfigConnection::config_read(&read_db)
            .await
            .agent_data_policy
            .conversation_title_max_chars as usize;
        let now = desk_agent_data_store::datetime::utc_now();
        let current_schema = i32::from(desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION);
        let running_order: Expr = Expr::case(
            Expr::col(agent_session::Column::TurnState)
                .is_in(ACTIVE_TURN_STATES)
                .and(Expr::col(agent_session::Column::LeaseDeadline).gt(now)),
            1,
        )
        .finally(0)
        .into();
        let projection_filter = Condition::any()
            .add(agent_session::Column::ConversationSchemaVersion.is_null())
            .add(agent_session::Column::ConversationSchemaVersion.ne(current_schema))
            .add(
                Condition::all()
                    .add(agent_session::Column::Surface.eq("ai_agent"))
                    .add(agent_session::Column::IsMain.eq(true))
                    .add(agent_session::Column::IsWorkbench.eq(false)),
            );
        let scan_budget = limit.saturating_mul(4);
        let mut summaries = Vec::new();
        let mut offset = 0_u64;
        let mut scanned = 0_u64;

        while (summaries.len() as u64) < limit && scanned < scan_budget {
            let need = std::cmp::min(limit - summaries.len() as u64, scan_budget - scanned);
            let rows = agent_session::Entity::find()
                .filter(agent_session::Column::ActorId.eq(actor_id))
                .filter(agent_session::Column::DeviceId.eq(device_id))
                .filter(projection_filter.clone())
                .filter(
                    agent_session::Column::ConversationId.not_in_subquery(
                        crate::entity::agent_subagent::Entity::find()
                            .select_only()
                            .column(crate::entity::agent_subagent::Column::ChildConversationId)
                            .into_query(),
                    ),
                )
                .order_by(running_order.clone(), sea_orm::Order::Desc)
                .order_by_desc(agent_session::Column::UpdatedAt)
                .order_by_asc(agent_session::Column::ConversationId)
                .offset(offset)
                .limit(need)
                .all(&read_db)
                .await
                .map_err(|e| internal(format!("list agent sessions: {e}")))?;
            let batch_len = rows.len() as u64;
            if batch_len == 0 {
                break;
            }
            scanned += batch_len;
            offset += batch_len;

            for row in rows {
                if row.conversation_schema_version != Some(current_schema) {
                    let Some(metadata) =
                        desk_diagnose_core::session::management::SessionManagementMetadata::decode(
                            &row.state_json,
                        )
                        .ok()
                    else {
                        continue;
                    };
                    if !metadata.matches_subject(&row.conversation_id, actor_id, device_id)
                        || metadata.surface != AgentSessionSurface::AiAgent
                        || !metadata.is_main()
                    {
                        continue;
                    }
                    summaries.push(SessionSummary {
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
                    continue;
                }
                let Ok(session) = PersistedAgentSession::decode_json(&row.state_json) else {
                    continue;
                };
                if session.conversation_id != row.conversation_id
                    || session.check_subject(actor_id, device_id).is_err()
                    || session.surface != AgentSessionSurface::AiAgent
                    || !session.agent_role.is_main()
                    || session.agent_role.workbench_id().is_some()
                {
                    continue;
                }
                let first_question = if title_limit <= MAX_PROJECTED_FIRST_QUESTION_CHARS {
                    row.first_question
                } else {
                    session
                        .conversation
                        .iter()
                        .find(|message| {
                            message.role == desk_diagnose_core::chat::ChatRole::User
                                && !desk_diagnose_core::permission_resume::is_resume_control_message(
                                    message,
                                )
                        })
                        .map(|message| message.text.clone())
                };
                summaries.push(SessionSummary {
                    session_id: row.conversation_id,
                    client_conversation_id: row.client_conversation_id,
                    title: desk_diagnose_core::conversation_title::display(
                        row.title,
                        first_question,
                        title_limit,
                    ),
                    created_at: row.created_at.to_rfc3339(),
                    updated_at: row.updated_at.to_rfc3339(),
                    active: is_active_turn_state(&row.turn_state)
                        && row.lease_deadline.is_some_and(|deadline| deadline > now),
                    message_count: usize::try_from(row.message_count).unwrap_or(0),
                });
            }
            if batch_len < need {
                break;
            }
        }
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
