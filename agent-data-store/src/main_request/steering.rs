//! Atomic promotion of an owner input. Hosts retain the session transaction.
pub mod stream;
use super::*;
use desk_agent_protocol::ai_agent::{AgentInputIntent, SteerTarget};

pub fn can_promote(row: &request::Model, now_ms: i64) -> bool {
    #[derive(Deserialize)]
    struct Pending {
        ask: Ask,
    }
    #[derive(Deserialize)]
    struct Ask {
        desktop: Option<desk_agent_protocol::desktop_assistance::DesktopInput>,
    }
    row.state == QUEUED
        && row.pending_input_json.as_ref().is_none_or(|raw| {
            serde_json::from_str::<Pending>(raw)
                .is_ok_and(|input| input.ask.desktop.is_none_or(|d| d.frame_ref_id.is_none()))
        })
        && row.input_revision.is_none()
        && !coordination::has_route(row)
        && !coordination::exhausted(row)
        && std::cmp::max(row.retry_at_ms, row.activation_retry_at_ms).is_none_or(|at| at <= now_ms)
}

pub async fn check_target(
    txn: &impl ConnectionTrait,
    session: &mut PersistedAgentSession,
    expected: &SteerTarget,
    row: &request::Model,
    targets: &[AgentInputTarget],
    message: &ChatMessage,
    now_ms: i64,
) -> Result<(), AgentStoreError> {
    let input = FrozenRequestInput::decode(row)?;
    let stale = AgentStoreError::Stale {
        current_revision: session.input_revision,
    };
    let current = session.steer_target();
    let reject = |reason: &str| {
        log::warn!(
            "agent steering request={} reason={reason} expected_phase={} actual_phase={:?}",
            row.request_id,
            expected.phase_version,
            current.as_ref().map(|t| t.phase_version)
        );
        stale
    };
    if !session.can_join_desktop_input(input.ask.desktop.as_ref()) {
        return Err(reject("desktop_source_changed"));
    }
    if !can_promote(row, now_ms) {
        return Err(reject("not_queued_or_due"));
    }
    if session.has_live_main_coordination(now_ms) {
        return Err(reject("coordination_active"));
    }
    let Some(target) = current.as_ref() else {
        return Err(reject("unavailable"));
    };
    let targets_turn = session.is_turn_target(target);
    if expected != target {
        if expected.anchor != target.anchor {
            return Err(reject("anchor_changed"));
        }
        if expected.control_revision != target.control_revision
            || expected.input_revision != target.input_revision
        {
            return Err(reject("revision_changed"));
        }
        // Only frozen queue entries may follow the same turn through tool and
        // planning phases. Rapid clicks may still be joining its open round.
        if !matches!(input.ask.intent, AgentInputIntent::Queue {})
            || !targets_turn
            || !(0..target.phase_version).contains(&expected.phase_version)
        {
            return Err(reject("phase_changed"));
        }
    }
    if input.issue_source.is_some()
        || input.authorization_expired(now_ms)
        || input.device_id != session.device_id
        || input.targets != targets
        || (session.device_id.is_empty() && session.agent_request_targets() != Some(targets))
        || message.message_id != row.client_message_id
        || message.text != input.ask.question
        || !desk_diagnose_core::permission_resume::latest_user_requirement(&session.conversation)
            .and_then(|m| m.data_envelope.as_ref())
            .is_some_and(|envelope| {
                envelope.allowed_destinations.as_slice() == std::slice::from_ref(&input.destination)
            })
    {
        return Err(AgentStoreError::Inaccessible);
    }
    if let Some(round) = session.steering.as_mut()
        && round.turn_id.is_some()
        && let Some(head) = round.members.first()
        && lock_open_round(txn, &head.main_request_id, None).await?
    {
        // A resumed claim has a fresh turn target. Keep its pending members
        // together without restoring the target invalidated by the stop.
        if round.target.control_revision != target.control_revision {
            round.targets_turn = targets_turn;
            round.target.clone_from(target);
        }
        round.turn_id = None;
    }
    session
        .accept_adjustment(target, &row.request_id, &row.client_message_id)
        .map_err(AgentStoreError::Invalid)?;
    desk_diagnose_core::proposal_review::withdraw_pause(session);
    Ok(())
}

/// Neither old activation claims nor retries may consume this row after promotion.
pub async fn activate(
    txn: &impl ConnectionTrait,
    row: &request::Model,
    session: &PersistedAgentSession,
    submitted: &SteerTarget,
    now_ms: i64,
) -> Result<bool, AgentStoreError> {
    use request::Column;
    let round = session
        .steering
        .as_ref()
        .ok_or(AgentStoreError::Inaccessible)?;
    let head = round.members.first().ok_or(AgentStoreError::Inaccessible)?;
    let claim = row
        .activation_claim
        .checked_add(1)
        .ok_or(AgentStoreError::Invalid("Activation claim exhausted"))?;
    // The round follows the live phase, but each receipt must match its original click.
    let target = serde_json::to_string(submitted)
        .map_err(|_| AgentStoreError::Invalid("Invalid steering target"))?;
    let result = pending_row_update(row)
        .filter(queued_and_due(now_ms))
        .filter(Column::InputRevision.is_null())
        .filter(Column::Coordinated.eq(false))
        .filter(Column::FirstDispatchJson.is_null())
        .filter(Column::ActivationClaim.eq(row.activation_claim))
        .col_expr(Column::ActivationClaim, Expr::value(claim))
        .col_expr(Column::ActivationAttempts, Expr::value(0))
        .col_expr(Column::ActivationRetryAtMs, Expr::value(None::<i64>))
        .col_expr(Column::RetryAtMs, Expr::value(None::<i64>))
        .col_expr(Column::SteerTargetJson, Expr::value(target))
        .col_expr(
            Column::SteeringHeadId,
            Expr::value(head.main_request_id.clone()),
        )
        .col_expr(Column::State, Expr::value(ACTIVATED))
        .col_expr(
            Column::InputRevision,
            Expr::value(signed(session.input_revision)?),
        )
        .col_expr(Column::UpdatedAtMs, Expr::value(now_ms))
        .exec(txn)
        .await?;
    Ok(result.rows_affected == 1)
}

/// Resolve the newest frozen input for a round selected by its stable head.
pub async fn driver(
    db: &impl ConnectionTrait,
    row: request::Model,
) -> Result<Option<request::Model>, AgentStoreError> {
    use request::Column;
    let Some(head) = &row.steering_head_id else {
        return Ok(Some(row));
    };
    Ok(request::Entity::find()
        .filter(Column::SteeringHeadId.eq(head))
        .filter(Column::State.eq(ACTIVATED))
        .filter(Column::PendingInputJson.is_not_null())
        .order_by_desc(Column::InputRevision)
        .one(db)
        .await?
        .map(|mut driver| {
            driver.reply_connection_id = row.reply_connection_id;
            driver.activation_attempts = row.activation_attempts;
            driver.activation_claim = row.activation_claim;
            driver
        }))
}

/// The driver supplies the shared device set and model destination. Each
/// earlier member also has its own expiring reads, issue access and skills.
pub async fn earlier_inputs(
    db: &impl ConnectionTrait,
    driver: &request::Model,
) -> Result<Vec<FrozenRequestInput>, AgentStoreError> {
    use request::Column;
    let Some(head) = &driver.steering_head_id else {
        return Ok(vec![]);
    };
    if head == &driver.request_id {
        return Ok(vec![]);
    }
    request::Entity::find()
        .filter(Column::SteeringHeadId.eq(head))
        .filter(Column::State.eq(ACTIVATED))
        .filter(Column::PendingInputJson.is_not_null())
        .filter(Column::InputRevision.lt(driver.input_revision))
        .all(db)
        .await?
        .iter()
        .map(FrozenRequestInput::decode)
        .collect()
}

/// The same head row serializes an append and the first planning release.
/// UPDATE acquires the write lock on both SQLite and PostgreSQL.
pub(super) async fn lock_open_round(
    db: &impl ConnectionTrait,
    head: &str,
    claim: Option<i64>,
) -> Result<bool, AgentStoreError> {
    use request::Column;
    Ok(request::Entity::update_many()
        .filter(Column::RequestId.eq(head))
        .filter(Column::State.eq(ACTIVATED))
        .filter(Column::PendingInputJson.is_not_null())
        .apply_if(claim, |q, c| q.filter(Column::ActivationClaim.eq(c)))
        .col_expr(Column::UpdatedAtMs, Expr::col(Column::UpdatedAtMs))
        .exec(db)
        .await?
        .rows_affected
        == 1)
}

#[derive(Clone)]
struct Revision {
    db: sea_orm::DatabaseConnection,
    conversation: String,
    input: i64,
}

tokio::task_local! {
    // Only the identity of the executing future. Authority always lives in the database.
    static EXECUTING: Revision;
}

pub async fn run<F: std::future::Future>(
    db: &sea_orm::DatabaseConnection,
    conversation: &str,
    input: Option<u64>,
    work: F,
) -> F::Output {
    let Some(input) = input else {
        return work.await;
    };
    let revision = Revision {
        db: db.clone(),
        conversation: conversation.into(),
        input: input as i64,
    };
    EXECUTING.scope(revision, work).await
}

impl Revision {
    async fn advanced(&self, db: &impl ConnectionTrait) -> Result<bool, AgentStoreError> {
        use request::Column;
        Ok(request::Entity::find()
            .filter(Column::ConversationId.eq(&self.conversation))
            .filter(Column::SteeringHeadId.is_not_null())
            .filter(Column::InputRevision.gt(self.input))
            .count(db)
            .await?
            > 0)
    }

    async fn release_on(
        &self,
        txn: &impl ConnectionTrait,
        lease: Option<u64>,
    ) -> Result<bool, AgentStoreError> {
        use request::Column;
        let Some(head) = request::Entity::find()
            .select_only()
            .column(Column::SteeringHeadId)
            .filter(Column::ConversationId.eq(&self.conversation))
            .filter(Column::InputRevision.eq(self.input))
            .filter(Column::PendingInputJson.is_not_null())
            .filter(Column::SteeringHeadId.is_not_null())
            .into_tuple::<String>()
            .one(txn)
            .await?
        else {
            // A different lease may have already released the same revision.
            return Ok(!stream::preparing() && !self.advanced(txn).await?);
        };
        let claim = stream::claim(&head, self.input);
        if (stream::preparing() && claim.is_none())
            || !lock_open_round(txn, &head, claim).await?
            || self.advanced(txn).await?
        {
            return Ok(false);
        }
        if let Some(token) = lease
            && request::Entity::find()
                .filter(Column::RequestId.eq(&head))
                .filter(Column::SteeringLease.eq(signed(token)?))
                .count(txn)
                .await?
                == 0
        {
            return Ok(false);
        }
        clear_recovery_payload(
            request::Entity::update_many(),
            jiff::Timestamp::now().as_millisecond(),
        )
        .filter(Column::SteeringHeadId.eq(head))
        .filter(Column::State.eq(ACTIVATED))
        .exec(txn)
        .await?;
        Ok(true)
    }
}

pub async fn superseded() -> bool {
    let Ok(rev) = EXECUTING.try_with(Clone::clone) else {
        return false;
    };
    rev.advanced(&rev.db).await.unwrap_or(false)
}

pub async fn wait_for_adjustment() {
    let Ok(rev) = EXECUTING.try_with(Clone::clone) else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        if rev.advanced(&rev.db).await.unwrap_or(false) {
            return;
        }
    }
}

pub fn interrupted() -> desk_agent_protocol::AgentError {
    desk_agent_protocol::AgentError {
        kind: desk_agent_protocol::AgentErrorKind::Cancelled,
        message: "This turn was superseded by a newer instruction.".into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    }
}

/// The caller commits this change together with the audited provider dispatch.
pub async fn release_on(
    txn: &impl ConnectionTrait,
    lease: Option<u64>,
) -> Result<(), AgentStoreError> {
    let Ok(rev) = EXECUTING.try_with(Clone::clone) else {
        return Ok(());
    };
    if rev.release_on(txn, lease).await? {
        Ok(())
    } else {
        Err(AgentStoreError::Inaccessible)
    }
}

/// Steering remains runnable while ordinary recovery pages are busy.
/// Local notifications only reduce latency. Every worker polls durable heads.
static READY: tokio::sync::Notify = tokio::sync::Notify::const_new();
pub fn notify() {
    READY.notify_one();
}

pub mod scan;
pub use scan::next_page;

pub async fn wait_for_scan() {
    tokio::select! {
        ()=READY.notified()=>{},
        ()=tokio::time::sleep(std::time::Duration::from_millis(350))=>{},
    }
}

/// A claimed turn ends with the owner's stop, even if the provider hasn't
/// been released. Leave the individual receipts and the ordinary queue intact.
pub async fn stop_preparing_on(
    txn: &impl ConnectionTrait,
    session: &mut PersistedAgentSession,
    now_ms: i64,
) -> Result<(), AgentStoreError> {
    use request::Column;
    let Some(round) = &session.steering else {
        return Ok(());
    };
    let head = round.members.first().ok_or(AgentStoreError::Inaccessible)?;
    if round.turn_id.is_none() {
        // Invalidate preparations even across a stop followed immediately by resume.
        request::Entity::update_many()
            .filter(Column::RequestId.eq(&head.main_request_id))
            .filter(Column::State.eq(ACTIVATED))
            .filter(Column::PendingInputJson.is_not_null())
            .col_expr(
                Column::ActivationClaim,
                Expr::col(Column::ActivationClaim).add(1_i64),
            )
            .exec(txn)
            .await?;
        return Ok(());
    }
    clear_recovery_payload(request::Entity::update_many(), now_ms)
        .filter(Column::SteeringHeadId.eq(&head.main_request_id))
        .filter(Column::State.eq(ACTIVATED))
        .filter(Column::PendingInputJson.is_not_null())
        .exec(txn)
        .await?;
    session.steering = None;
    session.handled_input_seq = session.latest_input_seq;
    Ok(())
}

/// Only the current owner's unclaimed input can acquire a new planning group.
/// A steering round also keeps its original budget ledger bound.
pub async fn resumed_source_on(
    txn: &impl ConnectionTrait,
    session: &PersistedAgentSession,
) -> Result<Option<Box<desk_diagnose_core::subagent::creation::CreationEnvelope>>, AgentStoreError>
{
    use crate::entity::agent_delegation_group as group;
    use desk_diagnose_core::subagent::{AgentRole, DelegationSource};
    use request::Column;
    let queued = if let Some(round) = &session.steering {
        if round.turn_id.is_some() {
            return Ok(None);
        }
        if round
            .members
            .last()
            .is_none_or(|last| last.input_revision != session.input_revision)
            || !has_unclaimed_input(session)
        {
            return Err(AgentStoreError::Inaccessible);
        }
        None
    } else {
        if !matches!(session.agent_role, AgentRole::Main)
            || session.scheduled_request.is_some()
            || session.focus_epoch.goal_segment.is_some()
            || !has_unclaimed_input(session)
        {
            return Ok(None);
        }
        let Some(row) = request::Entity::find()
            .filter(Column::ConversationId.eq(&session.conversation_id))
            .filter(Column::ActorId.eq(&session.actor_id))
            .filter(Column::InputRevision.eq(signed(session.input_revision)?))
            .filter(Column::State.eq(ACTIVATED))
            .filter(Column::SteeringHeadId.is_null())
            .filter(Column::FirstWorkerRequestId.is_null())
            .filter(Column::PendingInputJson.is_not_null())
            .one(txn)
            .await?
        else {
            return Ok(None);
        };
        if FrozenRequestInput::decode(&row)?.issue_source.is_some() {
            return Ok(None);
        }
        Some(row.request_id)
    };
    let group_id = session
        .delegation_group_id
        .as_ref()
        .ok_or(AgentStoreError::Inaccessible)?;
    let previous = group::Entity::find()
        .filter(group::Column::GroupId.eq(group_id))
        .filter(group::Column::RootConversationId.eq(&session.conversation_id))
        .filter(group::Column::ActorId.eq(&session.actor_id))
        .filter(group::Column::DeviceId.eq(&session.device_id))
        .filter(group::Column::ParentActive.eq(false))
        .filter(group::Column::SourceAdmission.eq("open"))
        .one(txn)
        .await?
        .ok_or(AgentStoreError::Inaccessible)?;
    let mut source = Box::new(crate::delegation_group::decode_creation(&previous)?);
    if queued.is_some()
        && (source.main_request_id != queued
            || !matches!(source.source, DelegationSource::UserInput { .. }))
    {
        return Ok(None);
    }
    if !matches!(source.source, DelegationSource::UserInput { input_revision } if input_revision == session.input_revision)
        || source.parent_control_revision >= session.control_revision
    {
        return Err(AgentStoreError::Inaccessible);
    }
    source.parent_control_revision = session.control_revision;
    Ok(Some(source))
}

/// Called with an expired native turn locked by the host. A pending head proves
/// the provider was not released; re-open only that exact preparation.
pub async fn reopen_preparing(
    txn: &impl ConnectionTrait,
    session: &mut PersistedAgentSession,
) -> Result<(), AgentStoreError> {
    use request::Column;
    let Some(round) = &mut session.steering else {
        return Ok(());
    };
    let Some(turn) = round.turn_id.as_ref() else {
        return Ok(());
    };
    if session.current_turn_id.as_ref() != Some(turn) || session.main_stopped {
        return Ok(());
    }
    let head = round.members.first().ok_or(AgentStoreError::Inaccessible)?;
    let reopened = request::Entity::update_many()
        .filter(Column::SteeringHeadId.eq(&head.main_request_id))
        .filter(Column::SteeringLease.eq(signed(session.lease_token)?))
        .filter(Column::State.eq(ACTIVATED))
        .filter(Column::PendingInputJson.is_not_null())
        .col_expr(Column::SteeringLease, Expr::value(None::<i64>))
        .col_expr(
            Column::ActivationClaim,
            Expr::col(Column::ActivationClaim).add(1_i64),
        )
        .exec(txn)
        .await?;
    if reopened.rows_affected == 0 {
        return Ok(());
    }
    for member in &round.members {
        let message = session
            .conversation
            .iter_mut()
            .find(|message| {
                message.message_id == member.client_message_id && message.role == ChatRole::User
            })
            .ok_or(AgentStoreError::Inaccessible)?;
        message.turn_id = None;
    }
    round.turn_id = None;
    Ok(())
}

// The session lock serializes a new member, a stop and a native claim.
// The head CAS also fences a previous owner of this same input revision.
fn preparation_update(
    driver: &request::Model,
    session: &PersistedAgentSession,
    now: i64,
) -> Result<Option<sea_orm::UpdateMany<request::Entity>>, AgentStoreError> {
    use request::Column;
    let Some(head) = &driver.steering_head_id else {
        return Ok(None);
    };
    if session.main_stopped
        || session.turn_state.is_active()
        || session.has_live_main_coordination(now)
        || session.execution_state.has_unresolved_outcome()
        || Some(signed(session.input_revision)?) != driver.input_revision
        || !session.steering.as_ref().is_some_and(|round| {
            round
                .members
                .first()
                .is_some_and(|m| &m.main_request_id == head)
                && round
                    .members
                    .last()
                    .is_some_and(|m| m.main_request_id == driver.request_id)
        })
    {
        return Ok(None);
    }
    Ok(Some(
        request::Entity::update_many()
            .filter(Column::RequestId.eq(head))
            .filter(Column::State.eq(ACTIVATED))
            .filter(Column::PendingInputJson.is_not_null())
            .filter(Column::ActivationAttempts.eq(driver.activation_attempts))
            .filter(Column::ActivationClaim.eq(driver.activation_claim))
            .filter(activation_due(now))
            .filter(retry_due(now)),
    ))
}

/// Take over the preparation without charging a failure for an interrupted owner.
pub async fn claim_preparation_on(
    txn: &impl ConnectionTrait,
    driver: &mut request::Model,
    session: &PersistedAgentSession,
    now: i64,
) -> Result<bool, AgentStoreError> {
    let Some(update) = preparation_update(driver, session, now)? else {
        return Ok(false);
    };
    let next = driver
        .activation_claim
        .checked_add(1)
        .ok_or(AgentStoreError::Inaccessible)?;
    if update
        .col_expr(request::Column::ActivationClaim, Expr::value(next))
        .exec(txn)
        .await?
        .rows_affected
        == 0
    {
        return Ok(false);
    }
    driver.activation_claim = next;
    Ok(true)
}

/// Called by the host under the same subject and session lock as fail_unclaimed.
/// A stale preparation does not consume a newer input's retry allowance.
pub async fn exhausted_on(
    txn: &impl ConnectionTrait,
    driver: &request::Model,
    session: &PersistedAgentSession,
    reason: MainRequestFailure,
    now: i64,
) -> Result<bool, AgentStoreError> {
    use request::Column;
    let Some(update) = preparation_update(driver, session, now)? else {
        return Ok(false);
    };
    let attempts = driver.activation_attempts + 1;
    let mut update = update.col_expr(Column::ActivationAttempts, Expr::value(attempts));
    let exhausted = reason != MainRequestFailure::ActivationFailed
        || attempts >= MAX_ACTIVATION_ATTEMPTS
        || (session.turn_state == desk_diagnose_core::session::TurnState::Failed
            && session
                .steering
                .as_ref()
                .is_some_and(|round| round.turn_id.is_some()));
    if !exhausted {
        update = update.col_expr(
            Column::ActivationRetryAtMs,
            Expr::value(now.saturating_add(5000_i64 << (attempts - 1))),
        );
    }
    let changed = update.exec(txn).await?.rows_affected;
    Ok(changed == 1 && exhausted)
}
