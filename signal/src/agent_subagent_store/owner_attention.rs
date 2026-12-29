//! Owner attention routes a subagent's questions and approvals to its main
//! conversation, and lists subagents with ended tasks the owner has not read.
use super::*;
use desk_agent_data_store::entity::agent_subagent as subagent_row;
use desk_signal_facade::controller::ai_agent_session::{
    AiAgentAttentionItemDto, AiAgentAttentionReason, AiAgentAttentionWorkRef,
};
use sea_orm::sea_query::Expr;
use sea_orm::{ExprTrait, QuerySelect, QueryTrait};
use std::collections::{HashMap, HashSet};

pub(crate) async fn augment_owner_attention_on<
    C: ConnectionTrait + crate::config::ConfigConnection,
>(
    db: &C,
    actor: &str,
    devices: Option<&HashSet<String>>,
    items: &mut Vec<AiAgentAttentionItemDto>,
) -> Result<(), DbErr> {
    let mut query = session_row::Entity::find()
        .filter(session_row::Column::ActorId.eq(actor))
        .filter(session_row::Column::ConversationSchemaVersion.eq(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
        )));
    if let Some(devices) = devices {
        if devices.is_empty() {
            return Ok(());
        }
        query = query.filter(session_row::Column::DeviceId.is_in(devices.iter().cloned()));
    }
    let mut sessions = HashMap::new();
    for row in query.all(db).await? {
        let Ok(session) = PersistedAgentSession::decode_json(&row.state_json) else {
            // Invalid current-format data must not block unrelated conversations.
            log::debug!(
                "Skipping invalid current-format agent snapshot in batch scan: {}",
                row.id
            );
            continue;
        };
        if session.surface == AgentSessionSurface::AiAgent
            && session.actor_id == actor
            && session.device_id == row.device_id
            && session.conversation_id == row.conversation_id
        {
            sessions.insert(row.conversation_id, session);
        }
    }
    let mut roots = HashMap::new();
    for (id, session) in &sessions {
        if session.agent_role.is_main() && !deleted_on(db, id).await? {
            roots.insert(id.clone(), session);
        }
    }
    let mut routed = Vec::with_capacity(items.len());
    for mut item in items.drain(..) {
        if let Some(identity) = sessions
            .get(&item.session_id)
            .and_then(|session| session.agent_role.subagent())
        {
            let Some(parent) = roots
                .get(&identity.root_conversation_id)
                .filter(|root| root.device_id == item.device_id)
            else {
                continue;
            };
            item.session_id = parent.conversation_id.clone();
            item.client_conversation_id = parent.client_conversation_id.clone();
            item.workbench =
                AiAgentAttentionWorkRef::from_session(parent, Some(identity.subagent_id.clone()));
        } else if let Some(parent) = roots.get(&item.session_id) {
            item.workbench = AiAgentAttentionWorkRef::from_session(parent, None);
        }
        routed.push(item);
    }
    *items = routed;
    use desk_agent_data_store::entity::agent_subagent_task as task_row;
    let unread_subagents = task_row::Entity::find()
        .select_only()
        .column(task_row::Column::Id)
        .filter(
            Expr::col((task_row::Entity, task_row::Column::SubagentId))
                .equals((subagent_row::Entity, subagent_row::Column::SubagentId)),
        )
        .filter(task_row::Column::OwnerReadAtMs.is_null())
        .filter(task_row::Column::EndedSeq.is_not_null())
        .into_query();
    let mut unread = subagent_row::Entity::find()
        .filter(subagent_row::Column::ActorId.eq(actor))
        .filter(subagent_row::Column::DeletedAtMs.is_null())
        .filter(Expr::exists(unread_subagents));
    if let Some(devices) = devices {
        unread = unread.filter(subagent_row::Column::DeviceId.is_in(devices.iter().cloned()));
    }
    for row in unread.all(db).await? {
        let Some(parent) = roots
            .get(&row.root_conversation_id)
            .filter(|root| root.device_id == row.device_id)
        else {
            continue;
        };
        if parent.agent_role.workbench_id().is_some() {
            continue;
        }
        items.push(AiAgentAttentionItemDto {
            attention_id: format!("subagent:{}:{}", row.subagent_id, row.ended_seq),
            session_id: parent.conversation_id.clone(),
            client_conversation_id: parent.client_conversation_id.clone(),
            device_id: parent.device_id.clone(),
            goal_id: None,
            request_id: Some(row.subagent_id.clone()),
            reason: AiAgentAttentionReason::SubAgentResult,
            state_version: u64::try_from(row.ended_seq).map_err(|_| invalid())?,
            updated_at_unix_ms: u64::try_from(row.updated_at).map_err(|_| invalid())?,
            deadline_unix_ms: None,
            workbench: None,
        });
    }
    Ok(())
}
