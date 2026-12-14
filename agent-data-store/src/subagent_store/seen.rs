//! Consume only task notifications that were visible to the main model.
//! The transaction owner has already fenced the parent conversation.

use super::*;
use crate::entity::agent_delegation_group as group_row;
use desk_diagnose_core::{
    session::PersistedAgentSession,
    subagent::{DelegationSource, seen::SeenTask},
};
use sea_orm::QueryTrait;
use std::collections::{BTreeMap, BTreeSet};

pub async fn consume_seen_on<C: ConnectionTrait>(
    db: &C,
    session: &PersistedAgentSession,
    seen: &[SeenTask],
    now_ms: i64,
) -> Result<(), AgentStoreError> {
    let group_id = session.delegation_group_id.as_deref().ok_or_else(corrupt)?;
    let turn = session.current_turn_id.as_deref().ok_or_else(corrupt)?;
    let root = session.conversation_id.as_str();
    let group = group_row::Entity::find()
        .filter(group_row::Column::GroupId.eq(group_id))
        .filter(group_row::Column::RootConversationId.eq(root))
        .filter(group_row::Column::ActorId.eq(&session.actor_id))
        .filter(group_row::Column::DeviceId.eq(&session.device_id))
        .one(db)
        .await?
        .ok_or_else(corrupt)?;
    let group = crate::delegation_group::decode_group(&group)?;
    if group.source
        != (DelegationSource::UserInput {
            input_revision: session.input_revision,
        })
        || group.parent_input_revision != session.input_revision
    {
        return Ok(());
    }

    let persistent = subagent_row::Entity::find()
        .select_only()
        .column(subagent_row::Column::SubagentId)
        .filter(subagent_row::Column::RootConversationId.eq(root))
        .filter(subagent_row::Column::EphemeralFork.eq(false))
        .filter(subagent_row::Column::SubagentId.is_in(seen.iter().map(|s| s.subagent_id.as_str())))
        .into_query();
    let tasks: BTreeSet<(String, String)> = task_row::Entity::find()
        .select_only()
        .columns([task_row::Column::TaskId, task_row::Column::SubagentId])
        .filter(task_row::Column::RootConversationId.eq(root))
        .filter(task_row::Column::GroupId.eq(group_id))
        .filter(task_row::Column::TaskId.is_in(seen.iter().map(|s| s.task_id.as_str())))
        .filter(task_row::Column::SubagentId.in_subquery(persistent))
        .into_tuple()
        .all(db)
        .await?
        .into_iter()
        .collect();

    // The task row can already have advanced. Compare the displayed revision
    // to the immutable mailbox payload, never to the current task state.
    let mut keys = BTreeMap::new();
    for item in seen {
        if !tasks.contains(&(item.task_id.clone(), item.subagent_id.clone())) {
            continue;
        }
        let key = |revision: u64| format!("state:{}:{revision}:to_main", item.task_id);
        keys.insert(key(item.revision), (item, false));
        if item.state.is_ended() {
            for old in item.revision.saturating_sub(2).max(1)..item.revision {
                keys.entry(key(old)).or_insert((item, true));
            }
        }
    }
    if keys.is_empty() {
        return Ok(());
    }
    let rows = mailbox_row::Entity::find()
        .filter(mailbox_row::Column::EntryKey.is_in(keys.keys().cloned()))
        .filter(mailbox_row::Column::RootConversationId.eq(root))
        .filter(mailbox_row::Column::Direction.eq(MailboxDirection::ToMain.as_str()))
        .filter(mailbox_row::Column::ConsumedAtMs.is_null())
        .filter(mailbox_row::Column::VoidedAtMs.is_null())
        .order_by_asc(mailbox_row::Column::Id)
        .all(db)
        .await?;
    let mut consumed = Vec::new();
    for row in rows {
        let (seen, older) = keys[&row.entry_key];
        if let MailboxContent::TaskStateChanged {
            task_id,
            state,
            revision,
            result,
            by: TaskActor::Subagent,
            ..
        } = MailboxPayload::decode(&row.payload_json)
            .map_err(|_| corrupt())?
            .content
            && row.subagent_id == seen.subagent_id
            && task_id == seen.task_id
            && if older {
                state == SubAgentTaskState::InProgress && result.is_none()
            } else {
                revision == seen.revision && state == seen.state
            }
        {
            consumed.push(row);
        }
    }
    if !consumed.is_empty() {
        consume_on(db, &consumed, turn, now_ms).await?;
    }
    Ok(())
}
