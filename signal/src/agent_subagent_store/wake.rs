//! Wake a main conversation with its subagents' updates. A wake is an
//! ordinary automatic turn of the conversation's current source: it spends
//! the chain's automation budget and appends the claimed entries as one
//! labelled notice. Scheduled runs claim their updates in their own rounds.
use super::*;
use desk_agent_data_store::subagent_store;
use desk_diagnose_core::{
    seam::ClaimTurnParams,
    session::TriggerOrigin,
    subagent::{
        mailbox::{self, MailboxDirection},
        wait::{WaitStatus, WaitTarget},
    },
};
use sea_orm::Set;

#[derive(Debug, Clone)]
pub struct ClaimedWake {
    pub session: PersistedAgentSession,
}

pub enum WakeOutcome {
    Claimed(Box<ClaimedWake>),
    /// Nothing to deliver now: no updates, the conversation is busy, its
    /// wait does not match, or its automation budget is spent.
    Idle,
}

/// A main conversation with undelivered subagent updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeCandidate {
    pub root_conversation_id: String,
    pub actor_id: String,
    pub device_id: String,
}

/// Whether the entries end the conversation's current wait, or wake it when
/// it waits for nothing.
fn wait_status(
    session: &PersistedAgentSession,
    entries: &[mailbox::ClaimedEntry],
    unfinished: &[String],
) -> Option<WaitStatus> {
    let Some(wait) = &session.subagent_wait else {
        return (!entries.is_empty()).then_some(WaitStatus::Ready);
    };
    if let WaitTarget::SkillFork { .. } = &wait.target {
        return unfinished.is_empty().then_some(WaitStatus::Ready);
    }
    if entries
        .iter()
        .any(|entry| wait.matches_update(entry.payload.content.task_id()))
    {
        return Some(WaitStatus::Ready);
    }
    // A wait for named tasks that have all ended can no longer be met.
    match &wait.target {
        WaitTarget::Updates { task_ids }
            if !task_ids.is_empty() && !task_ids.iter().any(|id| unfinished.contains(id)) =>
        {
            Some(WaitStatus::Unavailable)
        }
        _ => None,
    }
}

/// Pending updates for a main conversation and whether they end its wait.
pub(super) async fn pending_updates_on<C: ConnectionTrait>(
    db: &C,
    session: &PersistedAgentSession,
) -> Result<
    (
        Vec<desk_agent_data_store::entity::agent_subagent_mailbox::Model>,
        Vec<mailbox::ClaimedEntry>,
        Option<WaitStatus>,
    ),
    DbErr,
> {
    let pending = subagent_store::pending_on(
        db,
        MailboxDirection::ToMain,
        &session.conversation_id,
        desk_diagnose_core::subagent::MAX_CLAIMED_ENTRIES as u64,
    )
    .await
    .map_err(store_error)?;
    let claimed = subagent_store::claimed_entries_on(db, &pending)
        .await
        .map_err(store_error)?;
    let entries = mailbox::page(&claimed).to_vec();
    let watched = match session.subagent_wait.as_ref().map(|wait| &wait.target) {
        Some(WaitTarget::Updates { task_ids } | WaitTarget::SkillFork { task_ids, .. }) => {
            task_ids.as_slice()
        }
        _ => &[],
    };
    let unfinished = subagent_store::unfinished_of_on(db, &session.conversation_id, watched)
        .await
        .map_err(store_error)?;
    let status = wait_status(session, &entries, &unfinished);
    Ok((pending, entries, status))
}

/// Resolve the wait the updates end and append the updates to the turn the
/// session has just begun. Returns whether anything was delivered.
async fn deliver_on<C: ConnectionTrait>(
    db: &C,
    session: &mut PersistedAgentSession,
    turn_id: &str,
    now_ms: i64,
) -> Result<bool, DbErr> {
    let (pending, entries, status) = pending_updates_on(db, session).await?;
    let Some(status) = status else {
        return Ok(false);
    };
    if session.subagent_wait.is_some() {
        desk_diagnose_core::subagent::wait::resolve(session, status).map_err(|_| invalid())?;
    }
    if let Some(first) = entries.first() {
        session.append_subagent_notification(
            mailbox::main_notification(
                &mailbox::claim_message_id(&session.conversation_id, first.id),
                &entries,
            )
            .map_err(|_| invalid())?
            .with_turn_id(turn_id),
        );
        subagent_store::consume_on(db, &pending[..entries.len()], turn_id, now_ms)
            .await
            .map_err(store_error)?;
    }
    Ok(true)
}

/// Whether a goal waiting on its subagent wait can continue.
pub(crate) async fn goal_wait_ready_on<C: ConnectionTrait>(
    db: &C,
    session: &PersistedAgentSession,
    goal: &desk_diagnose_core::goal::GoalRun,
) -> Result<bool, DbErr> {
    let Some(wait) = &session.subagent_wait else {
        return Ok(false);
    };
    if goal.status_reason.as_deref() != Some(wait.wait_id.as_str()) {
        return Ok(false);
    }
    Ok(pending_updates_on(db, session).await?.2.is_some())
}

/// A goal segment takes the pending updates: goals are not woken separately.
pub(crate) async fn deliver_to_goal_slice_on<C: ConnectionTrait>(
    db: &C,
    session: &mut PersistedAgentSession,
    turn_id: &str,
    now_ms: i64,
) -> Result<(), DbErr> {
    deliver_on(db, session, turn_id, now_ms).await?;
    Ok(())
}

impl SubAgentStore {
    /// The main conversation a wake would claim.
    pub async fn main_session(
        &self,
        root: &str,
        actor: &str,
        device: &str,
    ) -> Result<Box<PersistedAgentSession>, DbErr> {
        parent_on(&self.db, root, actor, device).await
    }

    pub async fn wake_candidates(&self, limit: u64) -> Result<Vec<WakeCandidate>, DbErr> {
        use desk_agent_data_store::entity::{
            agent_subagent as subagent, agent_subagent_mailbox as entry,
        };
        use sea_orm::QuerySelect;
        let roots: Vec<String> = entry::Entity::find()
            .select_only()
            .column(entry::Column::RootConversationId)
            .filter(entry::Column::Direction.eq(MailboxDirection::ToMain.as_str()))
            .filter(entry::Column::ConsumedAtMs.is_null())
            .filter(entry::Column::VoidedAtMs.is_null())
            .filter(entry::Column::RootConversationId.not_like("schedule-run-%"))
            .distinct()
            .limit(limit)
            .into_tuple()
            .all(&self.db)
            .await?;
        let mut candidates = Vec::new();
        for root in roots {
            if let Some(row) = subagent::Entity::find()
                .filter(subagent::Column::RootConversationId.eq(&root))
                .one(&self.db)
                .await?
            {
                candidates.push(WakeCandidate {
                    root_conversation_id: root,
                    actor_id: row.actor_id,
                    device_id: row.device_id,
                });
            }
        }
        Ok(candidates)
    }

    /// Claim a wake turn of the main conversation with its pending updates.
    pub async fn claim_main_wake(
        &self,
        params: &ClaimTurnParams,
        automation_limit: u32,
    ) -> Result<WakeOutcome, DbErr> {
        if params.trigger_origin != TriggerOrigin::SubAgentCompletion
            || !desk_diagnose_core::subagent::valid_id(&params.turn_id)
            || params.conversation_id.starts_with("schedule-run-")
        {
            return Err(invalid());
        }
        let now = desk_utils::datetime::parse_rfc3339(&params.now)
            .map(desk_agent_data_store::datetime::to_database)
            .map_err(|_| invalid())?;
        let now_ms = now.timestamp_millis();
        let txn = desk_diagnose_core::future::boxed(|| async {
            crate::db::begin_write(&self.db, session_row::Entity).await
        })
        .await?;
        let row = session_row::Entity::find()
            .filter(session_row::Column::ConversationId.eq(&params.conversation_id))
            .filter(session_row::Column::ActorId.eq(&params.actor_id))
            .filter(session_row::Column::DeviceId.eq(&params.device_id))
            .one(&txn)
            .await?
            .ok_or_else(invalid)?;
        let mut session =
            PersistedAgentSession::decode_json(&row.state_json).map_err(|_| invalid())?;
        if !session.agent_role.can_create_subagents()
            || session.surface != desk_diagnose_core::session::AgentSessionSurface::AiAgent
        {
            return Err(invalid());
        }
        if session.version != row.version
            || !session.turn_state.can_claim()
            || row.lease_deadline.is_some_and(|deadline| deadline > now)
            || session.terminal_permission_request_id.is_some()
            || session.decision_pause.is_some()
            || session
                .owner_question
                .as_ref()
                .is_some_and(|question| question.open)
            || !session.pending_auto_triggers.is_empty()
            || !session.unclosed_tool_call_ids().is_empty()
            // A scheduled run holds the conversation until its settlement; the
            // mailbox keeps the updates for the wake after the release.
            || session.scheduled_request.is_some()
            || (session.subagent_wait.is_none()
                && session.automation_turns_used >= automation_limit)
        {
            return Ok(WakeOutcome::Idle);
        }
        // A goal takes the updates in its next segment.
        if crate::agent_goal_store::load_for_subject(
            &txn,
            &session.conversation_id,
            &session.actor_id,
            &session.device_id,
        )
        .await?
        .is_some()
            || pending_updates_on(&txn, &session).await?.2.is_none()
        {
            return Ok(WakeOutcome::Idle);
        }
        session
            .begin_turn(
                &params.turn_id,
                params.request_id.clone(),
                params.connection_id.clone(),
                params.policy_revision,
                params.current_pdp_scope.clone(),
                &params.now,
            )
            .map_err(|_| invalid())?;
        session.adopt_trigger(TriggerOrigin::SubAgentCompletion, &params.turn_id);
        if !deliver_on(&txn, &mut session, &params.turn_id, now_ms).await? {
            return Err(invalid());
        }
        let version = row.version.checked_add(1).ok_or_else(invalid)?;
        session.version = version;
        let changed = session_row::Entity::update_many()
            .set(session_row::ActiveModel {
                state_json: Set(session.encode_json_for_storage().map_err(|_| invalid())?),
                version: Set(version),
                lease_token: Set(i64::try_from(session.lease_token).map_err(|_| invalid())?),
                lease_deadline: Set(Some(
                    now + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_secs(90),
                    ),
                )),
                updated_at: Set(now),
                ..Default::default()
            })
            .filter(session_row::Column::Id.eq(row.id))
            .filter(session_row::Column::Version.eq(row.version))
            .filter(session_row::Column::LeaseToken.eq(row.lease_token))
            .exec(&txn)
            .await?;
        if changed.rows_affected != 1 {
            return Err(invalid());
        }
        desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
        Ok(WakeOutcome::Claimed(Box::new(ClaimedWake { session })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_diagnose_core::subagent::{
        mailbox::{ClaimedEntry, MailboxContent, MailboxPayload},
        wait::SubAgentWait,
    };

    fn entry(task_id: Option<&str>) -> ClaimedEntry {
        let content = match task_id {
            Some(task_id) => MailboxContent::TaskStateChanged {
                task_id: task_id.into(),
                title: "Disk usage".into(),
                state: desk_agent_protocol::ai_agent::subagent::SubAgentTaskState::Done,
                revision: 2,
                result: None,
                by: desk_diagnose_core::subagent::mailbox::TaskActor::Subagent,
            },
            None => MailboxContent::Message {
                task_id: None,
                text: "hello".into(),
            },
        };
        ClaimedEntry {
            id: 1,
            direction: MailboxDirection::ToMain,
            subagent_id: "agent-1".into(),
            subagent_name: "disk".into(),
            payload: MailboxPayload {
                content,
                label: desk_diagnose_core::model_message_labels::model_bound_user_message(
                    "issuing".into(),
                    "Check the disks".into(),
                    desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                        connection_id: "gateway".into(),
                        connection_revision: 1,
                        model_id: "model".into(),
                        profile_revision: 1,
                    },
                )
                .unwrap()
                .data_envelope
                .unwrap(),
                read_context: None,
            },
        }
    }

    fn waiting(task_ids: &[&str]) -> PersistedAgentSession {
        let mut session = PersistedAgentSession::new(
            "root",
            "1",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            "2026-11-26T00:00:00Z",
        );
        session.subagent_wait = Some(SubAgentWait {
            wait_id: "wait".into(),
            tool_call_id: "call".into(),
            result_message_id: "result".into(),
            target: WaitTarget::Updates {
                task_ids: task_ids.iter().map(|id| id.to_string()).collect(),
            },
        });
        session
    }

    #[test]
    fn an_idle_conversation_wakes_for_any_update() {
        let mut idle = waiting(&[]);
        idle.subagent_wait = None;
        assert_eq!(wait_status(&idle, &[], &[]), None);
        assert_eq!(
            wait_status(&idle, &[entry(None)], &[]),
            Some(WaitStatus::Ready)
        );
    }

    #[test]
    fn a_wait_for_named_tasks_ignores_other_tasks_until_they_all_end() {
        let session = waiting(&["task-a"]);
        let unfinished = vec!["task-a".to_string()];
        assert_eq!(
            wait_status(&session, &[entry(Some("task-b"))], &unfinished),
            None
        );
        assert_eq!(
            wait_status(&session, &[entry(Some("task-a"))], &unfinished),
            Some(WaitStatus::Ready)
        );
        // A message is not tied to a task, so it always ends the wait.
        assert_eq!(
            wait_status(&session, &[entry(None)], &unfinished),
            Some(WaitStatus::Ready)
        );
        assert_eq!(
            wait_status(&session, &[], &[]),
            Some(WaitStatus::Unavailable)
        );
    }
}
