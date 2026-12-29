//! Read-only discovery of main conversations with pending subagent updates.

use super::{MailboxDirection, mailbox_row as entry, subagent_row as agent};
use desk_diagnose_core::session::PersistedAgentSession;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    QueryTrait,
    sea_query::{Expr, Func},
};

#[derive(Debug, Clone, PartialEq, Eq, sea_orm::FromQueryResult)]
pub struct WakeCandidate {
    pub root_conversation_id: String,
    pub actor_id: String,
    pub device_id: String,
}

/// Skip busy snapshots before model preparation. Hosts must repeat this
/// check under the conversation lock, where the result is authoritative.
pub fn should_defer(session: &PersistedAgentSession) -> bool {
    session.main_stopped
        || !session.turn_state.can_claim()
        || session.terminal_permission_request_id.is_some()
        || session.decision_pause.is_some()
        || session.owner_question.as_ref().is_some_and(|q| q.open)
        || !session.pending_auto_triggers.is_empty()
        // The scheduled run holds the conversation until settlement.
        || session.scheduled_request.is_some()
        || crate::main_request::awaiting_owner_turn(session)
}

/// The cursor is local to a scan loop. Only a host's claim transaction can
/// consume entries. Freeze the mailbox ID ceiling so new roots cannot keep
/// the scanner from returning to roots that were previously busy.
#[derive(Default)]
pub struct WakeCursor {
    progress: Option<(String, i64)>,
}

impl WakeCursor {
    /// Whether the previous page ended the current sweep (wrapped to start).
    pub fn is_idle(&self) -> bool {
        self.progress.is_none()
    }

    pub async fn next_page(
        &mut self,
        db: &impl ConnectionTrait,
        limit: u64,
    ) -> Result<Vec<WakeCandidate>, DbErr> {
        let mut pending = entry::Entity::find()
            .select_only()
            .column(entry::Column::RootConversationId)
            .filter(entry::Column::Direction.eq(MailboxDirection::ToMain.as_str()))
            .filter(entry::Column::ConsumedAtMs.is_null())
            .filter(entry::Column::VoidedAtMs.is_null())
            .filter(entry::Column::RootConversationId.not_like("schedule-run-%"));
        if let Some((after, through)) = &self.progress {
            pending = pending
                .filter(entry::Column::RootConversationId.gt(after))
                .filter(entry::Column::Id.lte(*through));
        }
        let roots = pending
            .distinct()
            .order_by_asc(entry::Column::RootConversationId)
            .limit(limit)
            .into_tuple::<String>()
            .all(db)
            .await?;
        let Some(last) = roots.last() else {
            self.progress = None;
            return Ok(Vec::new());
        };
        // Idle sweeps and short pages need no high-water query.
        let next = if roots.len() as u64 == limit {
            let through = if let Some((_, through)) = &self.progress {
                Some(*through)
            } else {
                entry::Entity::find()
                    .select_only()
                    .column(entry::Column::Id)
                    .order_by_desc(entry::Column::Id)
                    .into_tuple::<i64>()
                    .one(db)
                    .await?
            };
            through.map(|id| (last.clone(), id))
        } else {
            None
        };

        // Select a single real identity per root, including for terminal
        // children. A deleted identity must not stall the rest of the page.
        let representatives = agent::Entity::find()
            .select_only()
            .expr(Func::min(Expr::col(agent::Column::Id)))
            .filter(agent::Column::RootConversationId.is_in(roots))
            .group_by(agent::Column::RootConversationId)
            .into_query();
        let candidates = agent::Entity::find()
            .select_only()
            .columns([
                agent::Column::RootConversationId,
                agent::Column::ActorId,
                agent::Column::DeviceId,
            ])
            .filter(agent::Column::Id.in_subquery(representatives))
            .order_by_asc(agent::Column::RootConversationId)
            .into_model::<WakeCandidate>()
            .all(db)
            .await?;
        self.progress = next;
        Ok(candidates)
    }
}
