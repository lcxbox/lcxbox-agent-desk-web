//! Start a subagent turn from its mailbox, under the child conversation's
//! lease. Claiming appends the entries as the subagent's input in the same
//! transaction, so a crash after the claim replays the same input.
use super::*;
use desk_agent_data_store::subagent_store;
use desk_diagnose_core::input_read_context::ReadContextSelection;
use desk_diagnose_core::{
    seam::ClaimTurnParams,
    session::TriggerOrigin,
    subagent::{
        mailbox::{self, MailboxContent, MailboxDirection},
        wait::{WaitStatus, WaitTarget},
    },
};
use sea_orm::Set;

#[derive(Debug, Clone)]
pub struct ClaimedMailboxTurn {
    pub session: PersistedAgentSession,
}

pub enum MailboxClaimOutcome {
    Claimed(Box<ClaimedMailboxTurn>),
    /// Nothing to start now: no entries, or the subagent is busy, waiting
    /// or deleted.
    Idle,
}

/// A turn the host starts for subagents: a subagent's next mailbox turn, or
/// a main conversation woken by its subagents' updates.
#[derive(Debug, Clone)]
pub enum SubAgentTurn {
    Child {
        session: Box<PersistedAgentSession>,
        /// Whether the device the subagent waits for is online.
        device_ready: bool,
        /// The read selection its main agent sent with the input.
        read_context: Option<Box<ReadContextSelection>>,
    },
    MainWake {
        session: Box<PersistedAgentSession>,
    },
}

impl SubAgentTurn {
    pub fn session(&self) -> &PersistedAgentSession {
        match self {
            Self::Child { session, .. } | Self::MainWake { session } => session,
        }
    }

    pub fn origin(&self) -> TriggerOrigin {
        match self {
            Self::Child { .. } => TriggerOrigin::SubAgentMailbox,
            Self::MainWake { .. } => TriggerOrigin::SubAgentCompletion,
        }
    }
}

/// A subagent that may have a turn to start.
#[derive(Debug, Clone)]
pub struct MailboxCandidate {
    pub row_id: i64,
    pub session: Box<PersistedAgentSession>,
    pub has_input: bool,
    /// The device id its device wait names, if it waits for one.
    pub waiting_device: Option<String>,
    pub read_context: Option<Box<ReadContextSelection>>,
}

impl SubAgentStore {
    /// Live subagents after `after_id` that have unclaimed input or wait for
    /// a device; idle ones are skipped without a write.
    pub async fn mailbox_candidates(
        &self,
        after_id: i64,
        limit: u64,
    ) -> Result<(Vec<MailboxCandidate>, Option<i64>), DbErr> {
        use desk_agent_data_store::entity::{
            agent_subagent as subagent, agent_subagent_mailbox as mailbox,
        };
        use sea_orm::{
            Condition, ConnectionTrait, ExprTrait, QuerySelect, QueryTrait, sea_query::Expr,
        };

        let read_db = self.db.read();
        let pending_mailbox = mailbox::Entity::find()
            .select_only()
            .column(mailbox::Column::Id)
            .filter(
                Expr::col((mailbox::Entity, mailbox::Column::SubagentId))
                    .equals((subagent::Entity, subagent::Column::SubagentId)),
            )
            .filter(mailbox::Column::Direction.eq(MailboxDirection::ToSubAgent.as_str()))
            .filter(mailbox::Column::ConsumedAtMs.is_null())
            .filter(mailbox::Column::VoidedAtMs.is_null())
            .into_query();
        let has_wait = match read_db.get_database_backend() {
            sea_orm::DatabaseBackend::Postgres => Expr::cust(
                "CASE WHEN strpos(agent_session.state_json, '\"subagent_wait\"') > 0 THEN (agent_session.state_json::jsonb ? 'subagent_wait' AND jsonb_typeof(agent_session.state_json::jsonb -> 'subagent_wait') = 'object') ELSE FALSE END",
            ),
            _ => Expr::cust(
                "CASE WHEN json_valid(agent_session.state_json) THEN json_type(agent_session.state_json, '$.subagent_wait') = 'object' ELSE 0 END",
            ),
        };
        // Exclude unexecutable or idle sessions in SQL before paging so they
        // cannot stall the cursor or trigger per-row reads on idle ticks.
        let executable = session_row::Entity::find()
            .select_only()
            .column(session_row::Column::Id)
            .filter(
                Expr::col((session_row::Entity, session_row::Column::ConversationId))
                    .equals((subagent::Entity, subagent::Column::ChildConversationId)),
            )
            .filter(session_row::Column::ConversationSchemaVersion.eq(i32::from(
                desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
            )))
            .filter(
                Condition::any()
                    .add(Expr::exists(pending_mailbox))
                    .add(has_wait),
            )
            .into_query();
        let rows = subagent::Entity::find()
            .filter(subagent::Column::Id.gt(after_id))
            .filter(Expr::exists(executable))
            .filter(subagent::Column::DeletedAtMs.is_null())
            .order_by_asc(subagent::Column::Id)
            .limit(limit)
            .all(&read_db)
            .await?;
        let next = (rows.len() as u64 == limit).then(|| rows.last().map_or(0, |row| row.id));
        let mut candidates = Vec::new();
        for row in rows {
            let session = tools::child_session_on(&read_db, &row).await?;
            let has_input = !subagent_store::pending_on(
                &read_db,
                MailboxDirection::ToSubAgent,
                &row.subagent_id,
                1,
            )
            .await
            .map_err(store_error)?
            .is_empty();
            let waiting_device = match session.subagent_wait.as_ref().map(|wait| &wait.target) {
                Some(WaitTarget::Device { target_ref }) => session
                    .admitted_agent_request_targets()
                    .and_then(|targets| {
                        targets.iter().find(|target| {
                            target.reference == *target_ref || target.device_id == *target_ref
                        })
                    })
                    .map(|target| target.device_id.clone())
                    .or_else(|| Some(String::new())),
                _ => None,
            };
            if !has_input && waiting_device.is_none() {
                continue;
            }
            let read_context =
                subagent_store::latest_read_context_on(&read_db, &row.subagent_id, true)
                    .await
                    .map_err(store_error)?
                    .map(|(selection, _)| Box::new(selection));
            candidates.push(MailboxCandidate {
                row_id: row.id,
                session,
                has_input,
                waiting_device,
                read_context,
            });
        }
        Ok((candidates, next))
    }

    /// Claim the subagent's next turn: its unclaimed entries, or the end of
    /// its device wait (`device_ready` says whether that device is online).
    pub async fn claim_mailbox_turn(
        &self,
        params: &ClaimTurnParams,
        device_ready: bool,
    ) -> Result<MailboxClaimOutcome, DbErr> {
        if params.trigger_origin != TriggerOrigin::SubAgentMailbox
            || !desk_diagnose_core::subagent::valid_id(&params.turn_id)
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
        let identity = session.agent_role.subagent().cloned().ok_or_else(invalid)?;
        let Some(subagent) = subagent_store::by_child_on(&txn, &session.conversation_id)
            .await
            .map_err(store_error)?
            .filter(|subagent| {
                subagent.deleted_at_ms.is_none() && subagent.subagent_id == identity.subagent_id
            })
        else {
            return Ok(MailboxClaimOutcome::Idle);
        };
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
            || !root_source_live_on(&txn, &identity.root_conversation_id, &session.actor_id).await?
        {
            return Ok(MailboxClaimOutcome::Idle);
        }
        let root = parent_on(
            &txn,
            &identity.root_conversation_id,
            &session.actor_id,
            &session.device_id,
        )
        .await?;
        let main_targets = root
            .admitted_agent_request_targets()
            .map(<[_]>::to_vec)
            .unwrap_or_default();
        let targets =
            subagent_store::effective_targets(&subagent, &main_targets).map_err(store_error)?;
        session
            .refresh_subagent_targets(&targets)
            .map_err(|_| invalid())?;
        // A device wait ends once its device is online or no longer one of
        // the subagent's; new entries wait for it.
        let wait_status = match session.subagent_wait.as_ref().map(|wait| &wait.target) {
            Some(WaitTarget::Device { target_ref }) => {
                let device = targets
                    .iter()
                    .find(|target| {
                        target.reference == *target_ref || target.device_id == *target_ref
                    })
                    .map(|target| target.device_id.clone());
                let current = match &device {
                    Some(device) => desk_agent_data_store::device_roster::permits_current_target(
                        &txn, &session, device,
                    )
                    .await
                    .map_err(store_error)?,
                    None => false,
                };
                if !current {
                    Some(WaitStatus::Unavailable)
                } else if device_ready {
                    Some(WaitStatus::Ready)
                } else {
                    return Ok(MailboxClaimOutcome::Idle);
                }
            }
            Some(WaitTarget::Updates { .. } | WaitTarget::SkillFork { .. }) => {
                return Err(invalid());
            }
            None => None,
        };
        let pending = subagent_store::pending_on(
            &txn,
            MailboxDirection::ToSubAgent,
            &subagent.subagent_id,
            desk_diagnose_core::subagent::MAX_CLAIMED_ENTRIES as u64,
        )
        .await
        .map_err(store_error)?;
        let claimed = subagent_store::claimed_entries_on(&txn, &pending)
            .await
            .map_err(store_error)?;
        let entries = mailbox::page(&claimed);
        if entries.is_empty() && wait_status.is_none() {
            return Ok(MailboxClaimOutcome::Idle);
        }
        if let Some(status) = wait_status {
            desk_diagnose_core::subagent::wait::resolve(&mut session, status)
                .map_err(|_| invalid())?;
        }
        // New entries start a new activation with a fresh quota; the end of
        // a device wait alone continues the current one.
        if !entries.is_empty() {
            let limits = crate::subagent_policy::read(&txn)
                .await
                .map_err(|_| invalid())?
                .limits;
            subagent_store::begin_activation_on(&txn, &subagent, limits, now_ms)
                .await
                .map_err(store_error)?;
            session.begin_subagent_activation().map_err(|_| invalid())?;
            // Each activation reads the owner's data the main conversation's
            // current source may use.
            let seed = match &root.delegation_group_id {
                Some(group_id) => group_row::Entity::find()
                    .filter(group_row::Column::GroupId.eq(group_id))
                    .filter(group_row::Column::RootConversationId.eq(&root.conversation_id))
                    .one(&txn)
                    .await?
                    .map(|row| decode_creation(&row))
                    .transpose()?
                    .map(|creation| {
                        if creation.is_pending_safety_review() {
                            return Err(invalid());
                        }
                        Ok(creation)
                    })
                    .transpose()?
                    .and_then(|creation| creation.agent_seed),
                None => None,
            };
            desk_diagnose_core::ai_agent::delegated_retrieval::DelegatedAgentSeed::bind(
                seed.as_deref(),
                &mut session,
            )
            .map_err(|_| invalid())?;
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
        session.adopt_trigger(TriggerOrigin::SubAgentMailbox, &params.turn_id);
        if let Some(first) = entries.first() {
            desk_agent_data_store::snapshot_input::claim(&txn, &session, &first.id.to_string())
                .await?;
        }
        if let Some(first) = entries.first() {
            session.conversation.push(
                mailbox::subagent_input(
                    &mailbox::claim_message_id(&session.conversation_id, first.id),
                    &params.turn_id,
                    entries,
                )
                .map_err(|_| invalid())?,
            );
            subagent_store::consume_on(&txn, &pending[..entries.len()], &params.turn_id, now_ms)
                .await
                .map_err(store_error)?;
        }
        let projection = crate::agent_session_store::AgentSessionProjection::from_session(&session);
        let version = row.version.checked_add(1).ok_or_else(invalid)?;
        session.version = version;
        let changed = crate::agent_session_store::apply_projection_to_update(
            session_row::Entity::update_many()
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
                .filter(session_row::Column::LeaseToken.eq(row.lease_token)),
            &projection,
        )
        .exec(&txn)
        .await?;
        if changed.rows_affected != 1 {
            return Err(invalid());
        }
        if !entries.is_empty() {
            desk_agent_data_store::agent_view_clock::bump_on(&txn, &subagent.root_conversation_id)
                .await?;
        }
        desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
        Ok(MailboxClaimOutcome::Claimed(Box::new(ClaimedMailboxTurn {
            session,
        })))
    }

    /// After a subagent turn ends: when it stopped with unfinished tasks and
    /// waits for nothing, or ran out of quota, tell the main agent once for
    /// this activation. The host never continues a subagent on its own.
    pub async fn notice_after_turn(
        &self,
        child_conversation_id: &str,
        quota_exhausted: bool,
    ) -> Result<(), DbErr> {
        let txn = crate::db::begin_write(&self.db, session_row::Entity).await?;
        let Some(subagent) = subagent_store::by_child_on(&txn, child_conversation_id)
            .await
            .map_err(store_error)?
            .filter(|subagent| subagent.deleted_at_ms.is_none())
        else {
            return Ok(());
        };
        let session = tools::child_session_on(&txn, &subagent).await?;
        let unfinished = subagent_store::unfinished_count_on(&txn, &subagent.subagent_id)
            .await
            .map_err(store_error)?;
        let pending_input = !subagent_store::pending_on(
            &txn,
            MailboxDirection::ToSubAgent,
            &subagent.subagent_id,
            1,
        )
        .await
        .map_err(store_error)?
        .is_empty();
        let waiting = session.turn_state.is_active()
            || session.subagent_wait.is_some()
            || session.terminal_permission_request_id.is_some()
            || session.decision_pause.is_some()
            || session
                .owner_question
                .as_ref()
                .is_some_and(|question| question.open)
            || !session.pending_auto_triggers.is_empty();
        if unfinished == 0 || pending_input || (waiting && !quota_exhausted) {
            return Ok(());
        }
        if subagent.ephemeral_fork {
            subagent_store::cancel_unfinished_on(
                &txn,
                &subagent,
                None,
                mailbox::TaskActor::SourceEnded,
                desk_agent_data_store::datetime::utc_now().timestamp_millis(),
            )
            .await
            .map_err(store_error)?;
            return txn.commit().await;
        }
        let unfinished_tasks = u32::try_from(unfinished).unwrap_or(u32::MAX);
        let (key, content) = if quota_exhausted {
            (
                format!("quota:{}:{}", subagent.subagent_id, subagent.activation),
                MailboxContent::QuotaExhausted { unfinished_tasks },
            )
        } else {
            (
                format!("stalled:{}:{}", subagent.subagent_id, subagent.activation),
                MailboxContent::Stalled { unfinished_tasks },
            )
        };
        subagent_store::notify_main_on(
            &txn,
            &subagent,
            &key,
            content,
            desk_agent_data_store::datetime::utc_now().timestamp_millis(),
        )
        .await
        .map_err(store_error)?;
        txn.commit().await
    }
}

/// The read selection of a subagent session's current input and when it
/// was sent; none for a main conversation.
pub(crate) async fn task_context_on<C: ConnectionTrait>(
    db: &C,
    session: &PersistedAgentSession,
) -> Result<Option<(Option<ReadContextSelection>, sea_orm::prelude::DateTimeUtc)>, DbErr> {
    let Some(identity) = session.agent_role.subagent() else {
        return Ok(None);
    };
    let found = subagent_store::latest_read_context_on(db, &identity.subagent_id, false)
        .await
        .map_err(store_error)?;
    let at = found.as_ref().map_or(0, |(_, at)| *at);
    Ok(Some((
        found.map(|(selection, _)| selection),
        sea_orm::prelude::DateTimeUtc::from_timestamp_millis(at).ok_or_else(invalid)?,
    )))
}
