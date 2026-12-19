//! Owner attention projected from durable goal and opening-request rows.
//! The projection carries no goal text or tool arguments into global UI.

use crate::config::connection::DatabaseConnection;
use desk_signal_facade::controller::ai_agent_session::AiAgentAttentionItemDto;
use std::collections::{HashMap, HashSet};

use desk_diagnose_core::dynamic_run::PermissionRequestState;
use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};
use sea_orm::{ColumnTrait, Condition, DbErr, EntityTrait, QueryFilter, QuerySelect};

use crate::entity::{
    agent_approval_delegation, agent_goal_open_request, agent_goal_run, agent_session,
};

pub async fn list_goal_attention(
    db: &DatabaseConnection,
    actor_id: &str,
    now_unix_ms: u64,
) -> Result<Vec<AiAgentAttentionItemDto>, DbErr> {
    let read_db = db.read();
    let db = &read_db;
    let goal_rows = agent_goal_run::Entity::find()
        .filter(agent_goal_run::Column::ActorId.eq(actor_id))
        .filter(agent_goal_run::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .all(db)
        .await?;
    let mut items = Vec::new();
    for row in goal_rows {
        let goal = crate::agent_goal_store::decode(&row)?;
        items.extend(AiAgentAttentionItemDto::for_goal(&goal, now_unix_ms));
    }

    let now = i64::try_from(now_unix_ms)
        .map_err(|_| DbErr::Custom("invalid owner attention clock".into()))?;
    let delegation_rows = agent_approval_delegation::Entity::find()
        .filter(agent_approval_delegation::Column::ActorId.eq(actor_id))
        .filter(agent_approval_delegation::Column::Status.eq("active"))
        .all(db)
        .await?;
    let mut delegated = HashSet::new();
    let mut default_available = None;
    for row in delegation_rows {
        let Ok(delegation) = crate::agent_approval_store::decode(&row) else {
            continue;
        };
        if delegation.is_system_default() {
            let available = match default_available {
                Some(value) => value,
                None => *default_available
                    .insert(crate::agent_approval_store::default_reviewer_available(db).await?),
            };
            if !available {
                continue;
            }
        }
        delegated.insert(row.conversation_id);
    }
    let open_rows = agent_goal_open_request::Entity::find()
        .filter(agent_goal_open_request::Column::ActorId.eq(actor_id))
        .filter(agent_goal_open_request::Column::Status.eq("pending"))
        .filter(agent_goal_open_request::Column::ExpiresAt.gt(now))
        .all(db)
        .await?;
    for row in open_rows {
        if delegated.contains(&row.conversation_id) {
            continue;
        }
        let request = crate::agent_goal_open_store::decode(&row)?;
        items.push(AiAgentAttentionItemDto::from_goal_open(&request));
    }

    let sessions = agent_session::Entity::find()
        .filter(agent_session::Column::ActorId.eq(actor_id))
        .filter(
            agent_session::Column::ConversationSchemaVersion.eq(i32::from(
                desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
            )),
        )
        .filter(
            Condition::any()
                .add(agent_session::Column::HasDecisionPause.eq(true))
                .add(agent_session::Column::PendingApprovalCount.gt(0)),
        )
        .all(db)
        .await?;
    let mut client_conversations: HashMap<String, Option<String>> = HashMap::new();
    for row in sessions {
        let Ok(session) = PersistedAgentSession::decode_json(&row.state_json) else {
            // Invalid current-format data must not block unrelated conversations.
            log::debug!(
                "Skipping invalid current-format agent snapshot in batch scan: {}",
                row.id
            );
            continue;
        };
        client_conversations.insert(
            row.conversation_id.clone(),
            session.client_conversation_id.clone(),
        );
        if session.surface != AgentSessionSurface::AiAgent || session.turn_state.is_active() {
            continue;
        }
        let automatic = delegated.contains(session.approval_delegation_conversation_id())
            && session.allows_delegated_review()
            && crate::agent_subagent_store::shared_approval_current_on(
                db,
                &session,
                jiff::Timestamp::now().as_millisecond(),
            )
            .await?;
        if let Some(pause) = &session.decision_pause
            && crate::decision_resume::awaiting_owner_on(
                db,
                &session,
                pause.kind,
                &pause.id,
                pause.requested_at_unix_ms,
            )
            .await?
        {
            items.push(AiAgentAttentionItemDto::from_decision(
                &row.conversation_id,
                &row.device_id,
                pause,
                session
                    .owner_question
                    .as_ref()
                    .filter(|w| w.open && w.view.wait_id == pause.id)
                    .and_then(|w| w.view.deadline_unix_ms),
                u64::try_from(row.updated_at.timestamp_millis()).unwrap_or_default(),
            ));
        }
        let handed_off = if automatic {
            crate::agent_approval_store::handed_off_permission_request_ids_on(
                db,
                &row.conversation_id,
                actor_id,
                &row.device_id,
                &session.permission_requests,
            )
            .await?
        } else {
            std::collections::HashSet::new()
        };
        for request in &session.permission_requests {
            if request.state == PermissionRequestState::Pending
                && request.input_revision == session.input_revision
                && (!automatic
                    || desk_diagnose_core::approval_review::requires_owner_decision(request)
                    || handed_off.contains(&request.request_id))
            {
                items.push(AiAgentAttentionItemDto::from_permission(
                    &row.conversation_id,
                    &row.device_id,
                    request,
                    u64::try_from(row.updated_at.timestamp_millis()).unwrap_or_default(),
                ));
            }
        }
    }
    let missing_ids: Vec<String> = items
        .iter()
        .map(|item| item.session_id.clone())
        .filter(|id| !client_conversations.contains_key(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if !missing_ids.is_empty() {
        let pairs: Vec<(String, Option<String>)> = agent_session::Entity::find()
            .select_only()
            .column(agent_session::Column::ConversationId)
            .column(agent_session::Column::ClientConversationId)
            .filter(agent_session::Column::ActorId.eq(actor_id))
            .filter(
                agent_session::Column::ConversationSchemaVersion.eq(i32::from(
                    desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
                )),
            )
            .filter(agent_session::Column::ConversationId.is_in(missing_ids))
            .into_tuple()
            .all(db)
            .await?;
        for (conversation_id, client_conversation_id) in pairs {
            client_conversations.insert(conversation_id, client_conversation_id);
        }
    }
    for item in &mut items {
        item.client_conversation_id = client_conversations
            .get(&item.session_id)
            .cloned()
            .flatten();
    }
    crate::agent_subagent_store::augment_owner_attention_on(db, actor_id, None, &mut items).await?;
    let deliveries =
        desk_agent_data_store::workbench::tasks::delivery_attention_on(db, actor_id, now).await?;
    items.extend(
        deliveries
            .into_iter()
            .map(|(workbench, request, artifact, updated)| {
                AiAgentAttentionItemDto::from_issue_reply(
                    actor_id, &workbench, &request, &artifact, updated,
                )
            }),
    );
    items.sort_by(|left, right| {
        right
            .updated_at_unix_ms
            .cmp(&left.updated_at_unix_ms)
            .then_with(|| left.attention_id.cmp(&right.attention_id))
    });
    Ok(items)
}
