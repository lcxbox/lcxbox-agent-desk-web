//! SQLite append-only event ledger for the OSS dynamic AI Agent run.

use crate::config::connection::{DatabaseConnection, DatabaseTransaction};
pub(crate) mod device_uploads;
mod external_reads;
pub(crate) mod input_context;
pub(crate) mod main_requests;
pub use desk_diagnose_core::input_read_context::ReadContextSelection;
pub use input_context::InputSubject;

use desk_agent_data_store::main_request::{
    self, FrozenRequestInput, OwnerAdmission, OwnerAdmissionResult,
};
use desk_agent_protocol::{AgentError, AgentErrorKind, AgentScope};
use desk_diagnose_core::chat::{ChatMessage, ChatRole};
use desk_diagnose_core::dynamic_run::{
    AGENT_RUN_EVENT_SCHEMA_VERSION, AgentInputTarget, AgentRunEvent, AgentRunEventKind,
    UserFollowupEvent,
};
use desk_diagnose_core::goal::{
    GoalLedgerEvent, GoalLimits, GoalModelBinding, GoalOpenRequestEvent, GoalOpenRequestState,
    GoalOpening, GoalRun,
};
use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};
#[cfg(test)]
use sea_orm::QueryOrder;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QuerySelect, Set, TransactionTrait,
};

use crate::entity::{agent_goal_open_request, agent_goal_run, agent_run_event, agent_session};

const APPEND_ATTEMPTS: usize = 5;

#[derive(Debug, Clone)]
pub struct AppendUserFollowupParams {
    pub client_timezone: String,
    /// Optional first-input choice; an existing conversation keeps its frozen mode.
    pub temporary_conversation: Option<bool>,
    pub event_id: String,
    pub run_id: String,
    pub client_conversation_id: Option<String>,
    pub actor_id: String,
    pub device_id: String,
    pub target_refs: Vec<String>,
    pub surface: AgentSessionSurface,
    pub policy_revision: i64,
    pub current_scope: AgentScope,
    pub read_context: Option<ReadContextSelection>,
    pub message: ChatMessage,
    pub created_at: String,
    /// The owner secrets this input entered. A native admission binds them to
    /// the conversation; an enqueued input links them to its request, which
    /// binds them when it is activated.
    pub entered_secret_refs: Vec<String>,
    /// Ordered owner upload IDs attached to this user message (0..=8).
    pub upload_ids: Vec<String>,
    /// Explicit `/skill-name` invocations attached to this user message.
    pub explicit_skills: Vec<desk_agent_protocol::ai_agent::ExplicitSkillInvocation>,
    /// Ordered device session upload references requested by the client (0..=16).
    pub device_upload_inputs: Vec<desk_agent_protocol::ai_agent::DeviceUploadInput>,
    /// Authoritative device-resolved session directories verified outside the
    /// database admission transaction (empty for enqueue-only or replay).
    pub verified_device_uploads: Vec<device_uploads::VerifiedDeviceUploadDir>,
}

#[derive(Debug, Clone)]
pub struct StartUserGoal {
    pub goal_id: String,
    pub previous_completed_goal_id: Option<String>,
    pub model_binding: GoalModelBinding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserFollowupAck {
    pub event_id: String,
    pub event_seq: u64,
    pub input_seq: u64,
    pub input_revision: u64,
    pub newly_appended: bool,
    pub already_handled: bool,
    pub main_request_id: Option<String>,
}

#[derive(Clone)]
pub struct SignalAgentRunEventStore {
    collaboration_input: Option<desk_agent_protocol::desktop_assistance::CollaborationInputKind>,
    db: DatabaseConnection,
}

impl SignalAgentRunEventStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            collaboration_input: None,
        }
    }

    pub(crate) fn with_collaboration_input(
        mut self,
        input: Option<desk_agent_protocol::desktop_assistance::CollaborationInputKind>,
    ) -> Self {
        self.collaboration_input = input;
        self
    }

    /// Append the user message and its ledger event in one SQLite transaction.
    /// Returning an ACK proves both are durable. Updating the session version
    /// also fences an already-running owner from committing a stale model result.
    pub async fn append_user_followup(
        &self,
        params: &AppendUserFollowupParams,
    ) -> Result<UserFollowupAck, AgentError> {
        self.admit_user_input(params, None, OwnerAdmission::Native)
            .await?
            .native()
            .map_err(|error| error.into_agent_error())
    }

    /// The first user message, queued goal, and both ledger events become
    /// visible together. The caller performs model/export preflight first.
    pub async fn append_user_goal(
        &self,
        params: &AppendUserFollowupParams,
        goal: StartUserGoal,
    ) -> Result<UserFollowupAck, AgentError> {
        self.admit_user_input(params, Some(goal), OwnerAdmission::Native)
            .await?
            .native()
            .map_err(|error| error.into_agent_error())
    }

    pub async fn admit_user_input(
        &self,
        params: &AppendUserFollowupParams,
        goal_start: Option<StartUserGoal>,
        admission: OwnerAdmission<'_>,
    ) -> Result<OwnerAdmissionResult<UserFollowupAck>, AgentError> {
        validate_append_params(params)?;
        if let Some(source) = admission.issue_source() {
            source.validate_purpose_message(&params.message)?;
        }
        if goal_start.is_some() && !matches!(admission, OwnerAdmission::Native) {
            return Err(internal("Goal input requires its native admission"));
        }
        let targetless = params.device_id.is_empty();
        for _ in 0..APPEND_ATTEMPTS {
            let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity)
                .await
                .map_err(|error| internal(format!("begin user follow-up transaction: {error}")))?;

            if crate::agent_subagent_store::deleted_on(&txn, &params.run_id)
                .await
                .map_err(|_| internal("conversation deletion state unavailable"))?
            {
                return Err(internal("conversation was deleted"));
            }
            let workbench_id = main_request::workbench_for_activation(
                &txn,
                admission,
                &params.actor_id,
                &params.run_id,
            )
            .await
            .map_err(|error| error.into_agent_error())?;
            let queue_id = workbench_id.as_deref().unwrap_or(&params.run_id);
            if let Some(workbench_id) = &workbench_id {
                if !targetless {
                    return Err(internal("workbench work must use the personal agent scope"));
                }

                if !main_requests::workbench_ready_on(
                    &txn,
                    &params.actor_id,
                    workbench_id,
                    parse_time(&params.created_at)?.timestamp_millis(),
                )
                .await?
                {
                    return Ok(OwnerAdmissionResult::Waiting);
                }
            }
            if let OwnerAdmission::Enqueue { ask, .. } = admission {
                check_queue_intent(params, ask)?;
                if let Some(queued) = main_request::replay(
                    &txn,
                    &params.actor_id,
                    &params.run_id,
                    ask,
                    &params.device_id,
                )
                .await
                .map_err(|error| error.into_agent_error())?
                {
                    txn.commit()
                        .await
                        .map_err(|_| internal("commit queued input replay"))?;
                    return Ok(OwnerAdmissionResult::Queued {
                        row: Box::new(queued),
                        waiting: None,
                    });
                }
            }

            if let Some(existing) = agent_run_event::Entity::find()
                .filter(agent_run_event::Column::EventId.eq(&params.event_id))
                .one(&txn)
                .await
                .map_err(|error| internal(format!("load user follow-up event: {error}")))?
            {
                let session_row = agent_session::Entity::find()
                    .filter(agent_session::Column::ConversationId.eq(&params.run_id))
                    .one(&txn)
                    .await
                    .map_err(|error| {
                        internal(format!("load idempotent user follow-up run: {error}"))
                    })?
                    .ok_or_else(|| internal("user follow-up event has no run"))?;
                let session =
                    input_context::decode_session(&session_row, InputSubject::from(params))?;
                if session.agent_role.workbench_id() != workbench_id.as_deref() {
                    return Err(internal("workbench replay differs from its source"));
                }
                if params.temporary_conversation.is_some_and(|value| {
                    session
                        .agent_data
                        .as_ref()
                        .is_none_or(|data| data.temporary != value)
                }) {
                    return Err(internal(
                        "temporary mode differs from the accepted conversation",
                    ));
                }
                let mut ack = ack_from_existing(&existing, params, &session)?;
                if let Some((request_id, claim)) = admission.activation() {
                    let queued = main_request::load(&txn, &params.actor_id, queue_id, request_id)
                        .await
                        .map_err(|error| error.into_agent_error())?
                        .filter(|queued| {
                            queued.client_message_id == params.message.message_id
                                && queued.input_revision == Some(ack.input_revision as i64)
                        })
                        .ok_or_else(|| {
                            internal("native input is not linked to this queue request")
                        })?;
                    // A newer attempt took the row over and admitted it; this
                    // stale first activation must not resume its input.
                    if claim.is_some_and(|claim| {
                        queued.activation_claim != claim || queued.steering_head_id.is_some()
                    }) {
                        return Ok(OwnerAdmissionResult::Waiting);
                    }
                    if queued.first_worker_request_id.is_some() {
                        txn.commit()
                            .await
                            .map_err(|_| internal("commit dispatched input replay"))?;
                        return Ok(OwnerAdmissionResult::Dispatched);
                    }
                    ack.main_request_id = Some(request_id.into());
                }
                if let Some(start) = &goal_start {
                    let row = agent_goal_run::Entity::find()
                        .filter(agent_goal_run::Column::GoalId.eq(&start.goal_id))
                        .filter(agent_goal_run::Column::ConversationId.eq(&params.run_id))
                        .one(&txn)
                        .await
                        .map_err(|error| internal(format!("load idempotent goal: {error}")))?
                        .ok_or_else(|| internal("goal input event has no goal"))?;
                    let goal = crate::agent_goal_store::decode(&row)
                        .map_err(|error| internal(format!("decode idempotent goal: {error}")))?;
                    let source_id = if goal.cancelled_before_first_claim() {
                        &goal.original_source_message_id
                    } else {
                        &goal.source_message_id
                    };
                    if source_id != &params.message.message_id
                        || goal.opening != GoalOpening::OwnerRequest
                        || goal
                            .previous_completion
                            .as_ref()
                            .map(|previous| previous.goal_id.as_str())
                            != start.previous_completed_goal_id.as_deref()
                    {
                        return Err(internal("idempotent goal input changed"));
                    }
                    if goal.cancelled_before_first_claim() {
                        return Err(desk_diagnose_core::goal::cancelled_goal_input_error());
                    }
                } else if let Some(next) = existing.event_seq.checked_add(1)
                    // Direct admission appends GoalOpened immediately after its input.
                    // A model proposal instead opens after a separate owner decision.
                    && agent_run_event::Entity::find()
                        .select_only().column(agent_run_event::Column::Id)
                        .filter(agent_run_event::Column::RunId.eq(&params.run_id))
                        .filter(agent_run_event::Column::EventSeq.eq(next))
                        .filter(agent_run_event::Column::Kind.eq(AgentRunEventKind::GoalOpened.as_str()))
                        .into_tuple::<i64>().one(&txn).await.map_err(|error| internal(format!("load goal opening: {error}")))?
                        .is_some()
                {
                    return Err(desk_agent_protocol::AgentError {
                        kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                        message: "This input was accepted as a goal.".into(),
                        retryable: false,
                        safe_for_model: false,
                        error_code: None,
                    });
                }
                txn.commit().await.map_err(|error| {
                    internal(format!("commit idempotent user follow-up: {error}"))
                })?;
                return Ok(OwnerAdmissionResult::Native(ack));
            }

            let mut targets = if params.target_refs.is_empty() {
                Vec::new()
            } else {
                desk_diagnose_core::future::send_phase(|| {
                    resolve_targets_on(&txn, &params.target_refs)
                })
                .await?
            };
            if !targets.is_empty()
                && let Some(roster) = desk_diagnose_core::future::boxed(|| {
                    desk_agent_data_store::device_roster::lock(&txn, &params.actor_id, queue_id)
                })
                .await
                .map_err(|error| error.into_agent_error())?
            {
                roster
                    .freeze(&mut targets)
                    .map_err(|_| internal("selected device is outside the coordinator roster"))?;
            }
            let row = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(&params.run_id))
                .one(&txn)
                .await
                .map_err(|error| internal(format!("load user follow-up run: {error}")))?;
            let now = parse_time(&params.created_at)?;
            let (mut session, old_version, existing_row_id) = match row {
                Some(row) => {
                    let mut session =
                        input_context::decode_session(&row, InputSubject::from(params))?;
                    session.version = row.version;
                    session
                        .check_subject(&params.actor_id, &params.device_id)
                        .map_err(|error| internal(format!("user follow-up subject: {error:?}")))?;
                    session
                        .check_surface(params.surface)
                        .map_err(|error| internal(format!("user follow-up surface: {error:?}")))?;
                    session.adopt_client_metadata(
                        params.client_conversation_id.as_deref(),
                        params.surface,
                    );
                    (session, row.version, Some(row.id))
                }
                None => (
                    new_input_session(params, workbench_id.as_deref(), admission)?,
                    0,
                    None,
                ),
            };

            if (workbench_id.is_some()
                && session.agent_role.workbench_id() != workbench_id.as_deref())
                || (session.agent_role.workbench_id().is_some()
                    && workbench_id.is_none()
                    && !matches!(admission, OwnerAdmission::Enqueue { .. }))
            {
                return Err(internal(
                    "workbench input requires its exact queued request",
                ));
            }
            if (!params.upload_ids.is_empty() || !params.device_upload_inputs.is_empty())
                && (workbench_id.is_some() || session.agent_role.workbench_id().is_some())
            {
                return Err(internal("workbench inputs cannot attach uploaded files"));
            }
            if session.agent_role.workbench_id().is_some()
                && targets
                    .iter()
                    .any(|target| target.member_generation.is_none())
            {
                return Err(internal("workbench targets require the coordinator roster"));
            }
            if let Some(selection) = &params.read_context {
                if targetless {
                    selection.validate_object_devices(&targets)?;
                }
                input_context::validate_selection(&session, selection, &params.message, now)?;
            }
            if !matches!(admission, OwnerAdmission::Enqueue { .. })
                && session.has_live_main_coordination(now.timestamp_millis())
            {
                return Ok(OwnerAdmissionResult::Waiting);
            }
            if goal_start.is_some() {
                main_request::require_goal_input_slot(&session)?;
            }
            // Only input the owner sent clears a stop mark; a subscription
            // activation does not.
            let mut owner_sourced = true;
            let activation = match admission {
                OwnerAdmission::Native => None,
                OwnerAdmission::Enqueue {
                    ask,
                    limit,
                    reply_connection_id,
                } => {
                    let (queued, waiting) = desk_diagnose_core::future::send_phase(|| {
                        enqueue_admitted_input_on(
                            &txn,
                            &session,
                            params,
                            ask,
                            limit,
                            reply_connection_id,
                            queue_id,
                            &targets,
                            now.timestamp_millis(),
                        )
                    })
                    .await?;
                    if ask.intent.steering().is_none() {
                        txn.commit()
                            .await
                            .map_err(|_| internal("commit queued agent input"))?;
                        return Ok(OwnerAdmissionResult::Queued {
                            row: queued,
                            waiting,
                        });
                    }
                    Some(*queued)
                }
                OwnerAdmission::Promote { request_id, .. } => {
                    let queued = desk_diagnose_core::future::send_phase(|| async {
                        let queued =
                            main_request::load(&txn, &params.actor_id, queue_id, request_id)
                                .await
                                .map_err(|error| error.into_agent_error())?
                                .ok_or_else(|| internal("queue entry unavailable"))?;
                        let frozen = FrozenRequestInput::decode(&queued)
                            .map_err(|e| e.into_agent_error())?;
                        check_queue_intent(params, &frozen.ask)?;
                        if params.read_context.as_ref() != Some(&frozen.reads)
                            || frozen.issue_source.is_some()
                        {
                            return Err(internal("queued input scope changed"));
                        }
                        desk_diagnose_core::future::send_phase(|| {
                            check_promotion_on(&txn, &params.actor_id, &frozen)
                        })
                        .await?;
                        Ok::<_, AgentError>(Box::new(queued))
                    })
                    .await?;
                    Some(*queued)
                }
                OwnerAdmission::Activate { request_id, .. }
                | OwnerAdmission::ClaimedActivate { request_id, .. } => {
                    let head = main_request::first_pending(&txn, &params.actor_id, queue_id)
                        .await
                        .map_err(|error| error.into_agent_error())?;
                    let Some(head) = head.filter(|row| row.request_id == request_id) else {
                        return Ok(OwnerAdmissionResult::Waiting);
                    };
                    // Only the attempt holding the row's latest claim may admit it.
                    if let Some((_, Some(claim))) = admission.activation()
                        && head.activation_claim != claim
                    {
                        return Ok(OwnerAdmissionResult::Waiting);
                    }
                    if desk_diagnose_core::future::boxed(|| {
                        main_requests::slot_held(&txn, &session)
                    })
                    .await?
                    {
                        return Ok(OwnerAdmissionResult::Waiting);
                    }
                    let authorization = desk_diagnose_core::future::send_phase(|| async {
                        let frozen = FrozenRequestInput::decode(&head)
                            .map_err(|error| error.into_agent_error())?;
                        if frozen.issue_source.as_deref() != admission.issue_source() {
                            return Err(internal("queued subscription source changed"));
                        }
                        check_queue_intent(params, &frozen.ask)?;
                        if frozen
                            != frozen
                                .capture_activation(
                                    &params.device_id,
                                    &targets,
                                    params.read_context.as_ref(),
                                    &params.message,
                                )
                                .map_err(|error| error.into_agent_error())?
                        {
                            return Err(internal(
                                "queued agent input scope or destination changed",
                            ));
                        }
                        frozen
                            .authorized_issue_on(
                                &txn,
                                &params.actor_id,
                                jiff::Timestamp::now().as_millisecond(),
                            )
                            .await
                            .map_err(|error| error.into_agent_error())
                    })
                    .await?;
                    match authorization {
                        main_request::IssueAuthorization::Owner => {}
                        main_request::IssueAuthorization::Subscribed(source) => {
                            session.bind_issue_work_source(&source).map_err(internal)?;
                            owner_sourced = false;
                        }
                        main_request::IssueAuthorization::Rejected => {
                            return Ok(OwnerAdmissionResult::SourceRejected);
                        }
                    }
                    Some(head)
                }
            };
            if let Some(queued) = activation.as_ref()
                && admission.steering().is_none()
            {
                let frozen =
                    desk_agent_data_store::main_request::FrozenRequestInput::decode(queued)
                        .map_err(|e| e.into_agent_error())?;
                if let Some(d) = frozen.ask.desktop.as_ref() {
                    let scope = desk_agent_protocol::desktop_assistance::DesktopScope {
                        mode_revision: d.mode_revision,
                        execution_scope: d.execution_scope,
                    };
                    if !owner_sourced || session.desktop_scope.is_some_and(|s| s != scope) {
                        return Ok(OwnerAdmissionResult::SourceRejected);
                    }
                    session.desktop_scope = Some(scope);
                }
                session.desktop = frozen.ask.desktop;
            }
            if let Some(expected) = admission.steering() {
                let queued = activation
                    .as_ref()
                    .ok_or_else(|| internal("steering input missing"))?;
                desk_diagnose_core::future::send_phase(|| {
                    main_request::steering::check_target(
                        &txn,
                        &mut session,
                        expected,
                        queued,
                        &targets,
                        &params.message,
                        now.timestamp_millis(),
                    )
                })
                .await
                .map_err(|e| e.into_agent_error())?;
            } else {
                session.steering = None;
                session.adjustment_budget_group_id = None;
            }
            desk_diagnose_core::future::send_phase(|| {
                desk_agent_data_store::owner_question::collaboration::replace_on(
                    &txn,
                    &mut session,
                    self.collaboration_input,
                    jiff::Timestamp::now().as_millisecond(),
                )
            })
            .await?;
            let prior_task_retrieval =
                desk_diagnose_core::ai_agent::data_access::task_retrieval_snapshot(&session);
            desk_diagnose_core::future::send_phase(|| {
                crate::agent_data_store::accept_input_on(
                    &txn,
                    &mut session,
                    &params.client_timezone,
                    params.temporary_conversation,
                    now.timestamp_millis().max(0) as u64,
                )
            })
            .await
            .map_err(|_| internal("agent data input could not be committed"))?;
            let pre_focus_wait_ends =
                desk_diagnose_core::model_observability::permission::PendingWaitEnds::snapshot_from_markers(
                    &session,
                );
            session.latest_input_seq = session
                .latest_input_seq
                .checked_add(1)
                .ok_or_else(|| internal("user input sequence exhausted"))?;
            session.input_revision = session
                .input_revision
                .checked_add(1)
                .ok_or_else(|| internal("user input revision exhausted"))?;
            session
                .bind_agent_input_targets(&targets)
                .map_err(internal)?;
            if targetless {
                crate::agent_data_store::bind_input_memory_devices(&mut session, &targets)
                    .map_err(internal)?;
            }
            // The new message and the approval fence commit atomically. Once the
            // ACK is visible, no permission request proposed against an older
            // requirement remains user-approvable.
            let (_, closed_wait_ids) = session
                .begin_focus_epoch(
                    session.input_revision,
                    params
                        .read_context
                        .iter()
                        .flat_map(|selection| selection.object_attachments.iter())
                        .map(|attachment| attachment.attachment_id.clone()),
                )
                .map_err(|error| internal(format!("start focus epoch: {error}")))?;
            let focus_wait_ends = pre_focus_wait_ends.retain_closed(&closed_wait_ids);
            if owner_sourced {
                session.clear_stop_mark();
            } else if !params.upload_ids.is_empty() || !params.device_upload_inputs.is_empty() {
                return Err(internal(
                    "external subscription inputs cannot attach uploaded files",
                ));
            }
            if params.explicit_skills.is_empty() {
                session.skills.reset_for_input(session.input_revision);
            } else if matches!(
                admit_explicit_skills_on(
                    &txn,
                    &params.actor_id,
                    &mut session.skills,
                    session.input_revision,
                    &params.explicit_skills,
                    owner_sourced,
                    activation.is_some(),
                )
                .await?,
                ExplicitSkillAdmission::SourceRejected
            ) {
                return Ok(OwnerAdmissionResult::SourceRejected);
            }
            let prepared_uploads = desk_diagnose_core::future::send_phase(|| {
                admit_uploads_on(
                    &txn,
                    &mut session,
                    params,
                    activation.as_ref().map(|queued| queued.request_id.as_str()),
                    now.timestamp_millis(),
                )
            })
            .await?;
            if !params.device_upload_inputs.is_empty() {
                let now_ms = u64::try_from(now.timestamp_millis())
                    .map_err(|_| internal("invalid device upload admission timestamp"))?;
                device_uploads::register_in_session(
                    &mut session,
                    &params.event_id,
                    &params.message.message_id,
                    &params.device_upload_inputs,
                    &params.verified_device_uploads,
                    now_ms,
                )?;
            }
            session.last_event_seq = session
                .last_event_seq
                .checked_add(1)
                .ok_or_else(|| internal("agent run event sequence exhausted"))?;
            let mut message = params.message.clone();
            if owner_sourced && !params.explicit_skills.is_empty() {
                let request = desk_diagnose_core::skills::catalog_request(&session);
                let catalog = desk_diagnose_core::future::boxed(|| {
                    crate::agent_skills::catalog(&txn, &params.actor_id, &request)
                })
                .await
                .map_err(|error| internal(format!("skill catalog unavailable: {error}")))?;
                desk_diagnose_core::skills::history::capture_explicit(
                    &session,
                    &mut message,
                    &catalog,
                )?;
            }
            session.conversation.push(message);
            session.updated_at = params.created_at.clone();

            let envelope = params
                .message
                .data_envelope
                .clone()
                .expect("validated user follow-up has a DataEnvelope");
            let event = AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: params.event_id.clone(),
                run_id: params.run_id.clone(),
                event_seq: session.last_event_seq,
                input_revision: session.input_revision,
                kind: AgentRunEventKind::UserFollowup,
                correlation_id: Some(params.message.message_id.clone()),
                source_envelope_ids: vec![envelope.envelope_id.clone()],
                result_envelope_ids: Vec::new(),
                created_at: params.created_at.clone(),
            };
            let followup = UserFollowupEvent {
                event: event.clone(),
                client_timezone: params.client_timezone.clone(),
                actor_id: params.actor_id.clone(),
                input_seq: session.latest_input_seq,
                message_id: params.message.message_id.clone(),
                message_envelope: envelope.clone(),
                targets: session
                    .agent_request_targets()
                    .expect("admitted input targets")
                    .to_vec(),
            };
            followup
                .validate()
                .map_err(|error| internal(format!("validate user follow-up event: {error}")))?;

            let goals = desk_diagnose_core::future::send_phase(|| {
                prepare_input_goals_on(
                    &txn,
                    params,
                    goal_start.as_ref(),
                    &mut session,
                    prior_task_retrieval,
                    now,
                )
            })
            .await?;
            session.version = if existing_row_id.is_some() {
                old_version
                    .checked_add(1)
                    .ok_or_else(|| internal("input session version exhausted"))?
            } else {
                0
            };
            desk_diagnose_core::future::boxed(|| {
                crate::agent_subagent_store::initialize_input_group_on(
                    &txn,
                    &mut session,
                    params.message.clone(),
                    params.read_context.clone(),
                    goals
                        .opened_goal
                        .as_ref()
                        .or_else(|| goals.revised_goal.as_ref().map(|(goal, _)| goal)),
                    now.timestamp_millis(),
                    desk_diagnose_core::subagent::creation::AcceptedOwnerSource {
                        targets: &followup.targets,
                        main_request_id: activation.as_ref().map(|row| row.request_id.as_str()),
                    },
                )
            })
            .await
            .map_err(|error| internal(format!("initialize delegation source: {error}")))?;
            let dispatched = match activation
                .as_ref()
                .filter(|row| row.first_dispatch_json.is_some())
            {
                Some(queued) => desk_diagnose_core::future::boxed(|| {
                    crate::agent_subagent_store::first_dispatch_on(&txn, &mut session, queued, now)
                })
                .await
                .map_err(|error| internal(format!("commit first Worker dispatch: {error}")))?,
                None => None,
            };
            if !desk_diagnose_core::future::send_phase(|| {
                persist_input_on(
                    &txn,
                    params,
                    &session,
                    existing_row_id,
                    old_version,
                    &followup,
                    now,
                )
            })
            .await?
            {
                txn.rollback().await.ok();
                continue;
            }
            if !desk_diagnose_core::future::send_phase(|| {
                write_input_goal_events_on(&txn, params, &goals, &envelope, now)
            })
            .await?
            {
                txn.rollback().await.ok();
                continue;
            }
            if let Some(queued) = &activation {
                let changed = if let Some(expected) = admission.steering() {
                    desk_diagnose_core::future::boxed(|| {
                        main_request::steering::activate(
                            &txn,
                            queued,
                            &session,
                            expected,
                            now.timestamp_millis(),
                        )
                    })
                    .await
                } else {
                    main_request::activate_with_dispatch(
                        &txn,
                        queued,
                        admission.activation().and_then(|(_, claim)| claim),
                        session.input_revision,
                        now.timestamp_millis(),
                        dispatched.as_deref(),
                    )
                    .await
                }
                .map_err(|error| error.into_agent_error())?;
                if !changed {
                    return Err(internal("queued agent input changed before activation"));
                }
            }
            desk_diagnose_core::future::send_phase(|| {
                persist_upload_tails_on(
                    &txn,
                    params,
                    &session,
                    activation.as_ref(),
                    &prepared_uploads,
                    now,
                )
            })
            .await?;
            txn.commit()
                .await
                .map_err(|error| internal(format!("commit user follow-up: {error}")))?;
            desk_diagnose_core::model_observability::permission::input_superseded(
                &session,
                now.timestamp_millis(),
                crate::model_metrics::runtime::submit,
            );
            if let Some(decision) = &goals.closed_request {
                desk_diagnose_core::model_observability::permission::goal_open_closed(
                    &decision.request,
                    now.timestamp_millis(),
                    crate::model_metrics::runtime::submit,
                );
            }
            if !focus_wait_ends.is_empty() {
                focus_wait_ends.submit(
                    now.timestamp_millis(),
                    crate::model_metrics::runtime::submit,
                );
            }
            if admission.steering().is_some() {
                main_request::steering::notify();
                let mut row = activation.expect("steering requires a request");
                if let OwnerAdmission::Promote { expected, .. } = admission {
                    log::info!(
                        "agent promotion request={} accepted expected_phase={} actual_phase={:?} input_revision={}",
                        row.request_id,
                        expected.phase_version,
                        session.steering.as_ref().map(|r| r.target.phase_version),
                        session.input_revision
                    );
                }
                row.input_revision = Some(session.input_revision as i64);
                row.state = "activated".into();
                row.steer_target_json = admission
                    .steering()
                    .map(|target| serde_json::to_string(target).expect("serializable target"));
                return Ok(OwnerAdmissionResult::Queued {
                    row: Box::new(row),
                    waiting: Some(false),
                });
            }
            if dispatched.is_some() {
                return Ok(OwnerAdmissionResult::Dispatched);
            }
            return Ok(OwnerAdmissionResult::Native(UserFollowupAck {
                event_id: event.event_id,
                event_seq: event.event_seq,
                input_seq: followup.input_seq,
                input_revision: event.input_revision,
                newly_appended: true,
                already_handled: false,
                main_request_id: activation.map(|queued| queued.request_id),
            }));
        }
        Err(transport(
            "user follow-up conflicted; retry with the same event id",
        ))
    }

    #[cfg(test)]
    pub async fn user_followups_after(
        &self,
        run_id: &str,
        input_seq: u64,
        limit: u64,
    ) -> Result<Vec<UserFollowupEvent>, AgentError> {
        let rows = agent_run_event::Entity::find()
            .filter(agent_run_event::Column::RunId.eq(run_id))
            .filter(agent_run_event::Column::Kind.eq(AgentRunEventKind::UserFollowup.as_str()))
            .filter(agent_run_event::Column::InputSeq.gt(to_i64("input_seq", input_seq)?))
            .order_by_asc(agent_run_event::Column::InputSeq)
            .limit(limit.min(128))
            .all(&self.db)
            .await
            .map_err(|error| internal(format!("load user follow-up events: {error}")))?;
        rows.into_iter()
            .map(|row| {
                let (event, _) = input_context::decode_event(&row)?;
                Ok(event)
            })
            .collect()
    }
}

#[expect(clippy::too_many_arguments)]
async fn enqueue_admitted_input_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    params: &AppendUserFollowupParams,
    ask: &desk_agent_protocol::ai_agent::AiAgentAsk,
    limit: u64,
    reply_connection_id: Option<&str>,
    queue_id: &str,
    targets: &[AgentInputTarget],
    timestamp_millis: i64,
) -> Result<
    (
        Box<desk_agent_data_store::entity::agent_main_request::Model>,
        Option<bool>,
    ),
    AgentError,
> {
    if !params.explicit_skills.is_empty() {
        let mut dry_run = session.skills.clone();
        let _ = admit_explicit_skills_on(
            txn,
            &params.actor_id,
            &mut dry_run,
            session.input_revision.saturating_add(1),
            &params.explicit_skills,
            true,
            false,
        )
        .await?;
    }
    let frozen = FrozenRequestInput::capture(
        ask,
        &params.device_id,
        targets,
        params.read_context.as_ref(),
        &params.message,
    )
    .map_err(|error| error.into_agent_error())?;
    let (queued, created) = desk_diagnose_core::future::boxed(|| {
        main_request::enqueue_tracked(
            txn,
            &params.actor_id,
            &params.run_id,
            &frozen,
            reply_connection_id,
            limit,
            timestamp_millis,
        )
    })
    .await
    .map_err(|error| error.into_agent_error())?;
    if created {
        // The request carries the input's secrets and uploads
        // until it is activated and binds them.
        desk_diagnose_core::future::boxed(|| {
            desk_agent_data_store::secret_store::link_request(
                txn,
                &params.actor_id,
                &params.entered_secret_refs,
                &queued.request_id,
            )
        })
        .await
        .map_err(|_| internal("queued input secrets could not be linked"))?;
        if !params.upload_ids.is_empty() {
            desk_diagnose_core::future::boxed(|| {
                desk_agent_data_store::upload_store::link_request(
                    txn,
                    &params.actor_id,
                    &params.upload_ids,
                    &queued.request_id,
                )
            })
            .await
            .map_err(|err| err.into_agent_error())?;
        }
    }
    let waiting = desk_diagnose_core::future::boxed(|| {
        main_requests::queued_waiting(txn, session, queue_id, &queued, timestamp_millis)
    })
    .await?;
    Ok((Box::new(queued), waiting))
}

async fn admit_uploads_on(
    txn: &DatabaseTransaction,
    session: &mut PersistedAgentSession,
    params: &AppendUserFollowupParams,
    request_id: Option<&str>,
    timestamp_millis: i64,
) -> Result<
    Box<Vec<desk_diagnose_core::conversation_attachment::batch::PreparedAttachment>>,
    AgentError,
> {
    if params.upload_ids.is_empty() {
        return Ok(Box::new(Vec::new()));
    }
    let now_ms = u64::try_from(timestamp_millis)
        .map_err(|_| internal("invalid upload admission timestamp"))?;
    let prepared = desk_diagnose_core::future::boxed(|| {
        desk_agent_data_store::upload_store::admit_input_uploads(
            txn,
            session,
            &params.actor_id,
            request_id,
            &params.message,
            &params.upload_ids,
            now_ms,
        )
    })
    .await?;
    Ok(Box::new(prepared))
}

async fn persist_upload_tails_on(
    txn: &DatabaseTransaction,
    params: &AppendUserFollowupParams,
    session: &PersistedAgentSession,
    activation: Option<&desk_agent_data_store::entity::agent_main_request::Model>,
    prepared_uploads: &[desk_diagnose_core::conversation_attachment::batch::PreparedAttachment],
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), AgentError> {
    desk_diagnose_core::future::boxed(|| {
        crate::agent_data_store::history::capture_user_input_on(
            txn,
            session,
            &params.message,
            now.timestamp_millis().max(0) as u64,
        )
    })
    .await
    .map_err(|_| internal("agent input history could not be committed"))?;
    desk_diagnose_core::future::boxed(|| {
        bind_input_secrets_on(txn, params, session, activation, now)
    })
    .await?;
    if !prepared_uploads.is_empty() {
        desk_diagnose_core::future::boxed(|| {
            crate::agent_attachment_store::insert_in(txn, session, prepared_uploads)
        })
        .await
        .map_err(|error| {
            match error {
            sea_orm::DbErr::Custom(message)
                if message
                    == desk_diagnose_core::conversation_attachment::batch::ATTACHMENT_QUOTA_ERROR =>
            {
                AgentError {
                    kind: AgentErrorKind::AttachmentCapacity,
                    message,
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                }
            }
            other => internal(format!("uploaded attachment storage failed: {other}")),
        }
        })?;
    }
    Ok(())
}

fn new_input_session(
    params: &AppendUserFollowupParams,
    workbench_id: Option<&str>,
    admission: OwnerAdmission<'_>,
) -> Result<Box<PersistedAgentSession>, AgentError> {
    let mut session = Box::new(if let Some(workbench_id) = workbench_id {
        let Some((request_id, _)) = admission.activation() else {
            unreachable!()
        };
        PersistedAgentSession::new_workbench_coordinator(
            &params.actor_id,
            workbench_id,
            Some(request_id),
            params.policy_revision,
            params.current_scope.clone(),
            &params.created_at,
        )
        .map_err(internal)?
    } else {
        PersistedAgentSession::new(
            params.run_id.clone(),
            params.actor_id.clone(),
            params.device_id.clone(),
            params.policy_revision,
            params.current_scope.clone(),
            params.created_at.clone(),
        )
    });
    session.adopt_client_metadata(params.client_conversation_id.as_deref(), params.surface);
    Ok(session)
}

/// Return false when the original SQLite transaction must roll back and retry.
async fn persist_input_on(
    txn: &DatabaseTransaction,
    params: &AppendUserFollowupParams,
    session: &PersistedAgentSession,
    row_id: Option<i64>,
    old_version: i64,
    followup: &UserFollowupEvent,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<bool, AgentError> {
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(session);
    let state_json = session
        .encode_json_for_storage()
        .map_err(|error| internal(format!("encode user follow-up run: {error}")))?;
    if let Some(row_id) = row_id {
        let new_version = session.version;
        let result = crate::agent_session_store::apply_projection_to_update(
            agent_session::Entity::update_many()
                .col_expr(
                    agent_session::Column::StateJson,
                    sea_orm::sea_query::Expr::value(state_json),
                )
                .col_expr(
                    agent_session::Column::Version,
                    sea_orm::sea_query::Expr::value(new_version),
                )
                .col_expr(
                    agent_session::Column::UpdatedAt,
                    sea_orm::sea_query::Expr::value(now),
                )
                .filter(agent_session::Column::Id.eq(row_id))
                .filter(agent_session::Column::Version.eq(old_version)),
            &projection,
        )
        .exec(txn)
        .await
        .map_err(|error| internal(format!("save user follow-up run: {error}")))?;
        if result.rows_affected != 1 {
            return Ok(false);
        }
    } else {
        let mut active = agent_session::ActiveModel {
            conversation_id: Set(params.run_id.clone()),
            actor_id: Set(params.actor_id.clone()),
            device_id: Set(params.device_id.clone()),
            conversation_schema_version: Set(Some(i32::from(
                desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
            ))),
            state_json: Set(state_json),
            version: Set(0),
            lease_token: Set(0),
            lease_deadline: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        crate::agent_session_store::apply_projection_to_active(&mut active, &projection);
        let inserted = active.insert(txn).await;
        if inserted.is_err() {
            return Ok(false);
        }
    }

    insert_input_event_on(txn, followup, params.read_context.as_ref(), now).await
}

async fn insert_input_event_on(
    txn: &DatabaseTransaction,
    followup: &UserFollowupEvent,
    selection: Option<&ReadContextSelection>,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<bool, AgentError> {
    let event = &followup.event;
    let payload_json = input_context::encode_event(followup, selection)?;
    let event_row = agent_run_event::ActiveModel {
        event_id: Set(event.event_id.clone()),
        run_id: Set(event.run_id.clone()),
        event_seq: Set(to_i64("event_seq", event.event_seq)?),
        input_revision: Set(to_i64("input_revision", event.input_revision)?),
        kind: Set(event.kind.as_str().into()),
        correlation_id: Set(event.correlation_id.clone()),
        input_seq: Set(Some(to_i64("input_seq", followup.input_seq)?)),
        actor_id: Set(Some(followup.actor_id.clone())),
        source_envelope_ids_json: Set(serde_json::to_string(&event.source_envelope_ids)
            .map_err(|error| internal(format!("encode source envelope ids: {error}")))?),
        result_envelope_ids_json: Set("[]".into()),
        payload_json: Set(payload_json),
        payload_schema_version: Set(input_context::payload_version(selection)),
        created_at: Set(now),
        ..Default::default()
    };
    Ok(event_row.insert(txn).await.is_ok())
}

/// Bind the secrets of the admitted input to its conversation, in the
/// admission transaction: a native input binds the secrets it entered, an
/// activated queued request those it carried since it was queued.
async fn bind_input_secrets_on(
    txn: &DatabaseTransaction,
    params: &AppendUserFollowupParams,
    session: &PersistedAgentSession,
    activation: Option<&desk_agent_data_store::entity::agent_main_request::Model>,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), AgentError> {
    use desk_agent_data_store::secret_store::{self, SecretBinding};
    let (scope_id, container_id) = session.agent_role.secret_scope(&params.run_id);
    let binding = SecretBinding {
        scope_id,
        container_id,
        source_conversation_id: &params.run_id,
        source_message_id: &params.message.message_id,
    };
    let bound = match activation {
        Some(queued) => {
            secret_store::bind_request(
                txn,
                &params.actor_id,
                &queued.request_id,
                &binding,
                now.timestamp_millis(),
            )
            .await
        }
        None => {
            secret_store::bind_entered(
                txn,
                &params.actor_id,
                &params.entered_secret_refs,
                &binding,
                now.timestamp_millis(),
            )
            .await
        }
    };
    bound
        .map(|_| ())
        .map_err(|_| internal("input secrets could not be bound"))
}

// Owned Goal after-image for the original input transaction. Preparing this
// state neither commits the input nor changes its approval/budget fences.
struct PreparedInputGoals {
    opened_goal: Option<GoalRun>,
    revised_goal: Option<(GoalRun, (u64, u64))>,
    closed_request: Option<GoalOpenRequestEvent>,
    goal_event_seq: u64,
}

async fn prepare_input_goals_on(
    db: &DatabaseTransaction,
    params: &AppendUserFollowupParams,
    goal_start: Option<&StartUserGoal>,
    session: &mut PersistedAgentSession,
    prior_task_retrieval: Option<
        Box<desk_diagnose_core::ai_agent::data_access::TaskRetrievalSnapshot>,
    >,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Box<PreparedInputGoals>, AgentError> {
    let mut goals = Box::new(PreparedInputGoals {
        opened_goal: None,
        revised_goal: None,
        closed_request: None,
        goal_event_seq: 0,
    });
    let active_goal_row = agent_goal_run::Entity::find()
        .filter(agent_goal_run::Column::ConversationId.eq(&params.run_id))
        .filter(agent_goal_run::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(db)
        .await
        .map_err(|error| internal(format!("load active goal: {error}")))?;
    if session.steering.is_some() && active_goal_row.is_some() {
        return Err(internal("Goal inputs cannot be steered"));
    }
    goals.opened_goal = if let Some(start) = &goal_start {
        if active_goal_row.is_some() {
            return Err(internal("this conversation already has an active goal"));
        }
        desk_diagnose_core::agent_policy::require_current_policy(params.policy_revision)?;
        let queued_id = main_request::owner_request_id(
            &params.actor_id,
            &params.run_id,
            &params.message.message_id,
        );
        if main_request::load(db, &params.actor_id, &params.run_id, &queued_id)
            .await
            .map_err(|error| error.into_agent_error())?
            .is_some()
        {
            return Err(internal(
                "This input was already queued as an ordinary request",
            ));
        }
        session.policy_revision = params.policy_revision;
        let opened_at = u64::try_from(now.timestamp_millis())
            .map_err(|_| internal("invalid goal opening time"))?;
        let mut goal = GoalRun::new(
            start.goal_id.clone(),
            params.run_id.clone(),
            params.actor_id.clone(),
            session
                .single_agent_request_target()
                .map_err(internal)?
                .clone(),
            params.device_id.clone(),
            params.message.text.clone(),
            params.message.message_id.clone(),
            GoalOpening::OwnerRequest,
            start.model_binding.clone(),
            session.input_revision,
            opened_at,
            GoalLimits::default(),
        )
        .map_err(|error| internal(format!("invalid goal opening: {error:?}")))?;
        goal.apply_budget_policy(
            &crate::goal_budget_policy::read(db)
                .await
                .map_err(|error| internal(format!("read goal budget policy: {error}")))?,
        )
        .map_err(|error| internal(format!("apply goal budget policy: {error:?}")))?;
        // The owner's own message is the goal text.
        let owner_source = desk_diagnose_core::model_content::StoredTextSource::owner(
            &params.actor_id,
            params.policy_revision as u64,
        );
        goal.text_sources.goal_text = Some(owner_source.clone());
        goal.text_sources.original_goal_text = Some(owner_source);
        if let Some(previous_id) = &start.previous_completed_goal_id {
            let previous = crate::agent_goal_store::load_completed_on(
                db,
                previous_id,
                &params.run_id,
                &params.actor_id,
                &params.device_id,
            )
            .await
            .map_err(|_| internal("previous completed goal is unavailable"))?;
            goal = goal
                .with_previous_completed(&previous)
                .map_err(|_| internal("previous completed goal is invalid"))?;
        }
        session.last_event_seq = session
            .last_event_seq
            .checked_add(1)
            .ok_or_else(|| internal("goal opening event sequence exhausted"))?;
        Some(goal)
    } else {
        None
    };
    if let Some(goal) = &goals.opened_goal {
        desk_diagnose_core::ai_agent::data_access::bind_opened_task(
            session,
            &goal.goal_id,
            goal.deadline_unix_ms,
        )
        .map_err(internal)?;
    }
    goals.revised_goal = if goal_start.is_none() {
        if let Some(row) = active_goal_row.as_ref() {
            let mut goal = crate::agent_goal_store::decode(row)
                .map_err(|error| internal(format!("decode active goal: {error}")))?;
            if goal.owner_id != params.actor_id || goal.device_id != params.device_id {
                return Err(internal("active goal subject mismatch"));
            }
            desk_diagnose_core::ai_agent::data_access::preserve_active_task(
                session,
                prior_task_retrieval,
                &goal.goal_id,
                goal.deadline_unix_ms,
            )
            .map_err(internal)?;
            let prior = (goal.state_version, goal.lease_epoch);
            let now_ms = u64::try_from(now.timestamp_millis())
                .map_err(|_| internal("invalid goal revision time"))?
                .max(goal.updated_at_unix_ms);
            goal.revise_input(session.input_revision, now_ms)
                .map_err(|error| internal(format!("revise goal for new input: {error:?}")))?;
            session.last_event_seq = session
                .last_event_seq
                .checked_add(1)
                .ok_or_else(|| internal("goal revision event sequence exhausted"))?;
            Some((goal, prior))
        } else {
            None
        }
    } else {
        None
    };

    goals.goal_event_seq = session.last_event_seq;
    goals.closed_request = if let Some(pending_row) = agent_goal_open_request::Entity::find()
        .filter(agent_goal_open_request::Column::ConversationId.eq(&params.run_id))
        .filter(agent_goal_open_request::Column::Status.eq("pending"))
        .one(db)
        .await
        .map_err(|error| internal(format!("load pending goal request: {error}")))?
    {
        let mut pending = crate::agent_goal_open_store::decode(&pending_row)
            .map_err(|error| internal(format!("decode pending goal request: {error}")))?;
        if pending.owner_id != params.actor_id || pending.device_id != params.device_id {
            return Err(internal("pending goal request subject mismatch"));
        }
        let now_ms = u64::try_from(now.timestamp_millis())
            .map_err(|_| internal("invalid goal request clock"))?
            .max(pending.created_at_unix_ms);
        let state = if now_ms >= pending.expires_at_unix_ms {
            GoalOpenRequestState::Expired
        } else {
            GoalOpenRequestState::Withdrawn
        };
        let decision_event_id = GoalOpenRequestEvent::id_for(
            &pending.request_id,
            state,
            AgentRunEventKind::GoalOpenDecided,
        )
        .map_err(|error| internal(format!("identify closed goal request: {error:?}")))?;
        pending
            .close(state, decision_event_id, now_ms)
            .map_err(|error| internal(format!("close superseded goal request: {error:?}")))?;
        if !crate::agent_goal_open_store::replace_pending_on(db, &pending)
            .await
            .map_err(|error| internal(format!("save superseded goal request: {error}")))?
        {
            return Err(internal(
                "pending goal request changed while accepting input",
            ));
        }
        session.last_event_seq = session
            .last_event_seq
            .checked_add(1)
            .ok_or_else(|| internal("goal request decision event sequence exhausted"))?;
        Some(
            GoalOpenRequestEvent::new(
                &pending,
                AgentRunEventKind::GoalOpenDecided,
                session.last_event_seq,
                params.created_at.clone(),
            )
            .map_err(|error| internal(format!("create goal request decision event: {error:?}")))?,
        )
    } else {
        None
    };

    Ok(goals)
}

async fn write_input_goal_events_on(
    db: &DatabaseTransaction,
    params: &AppendUserFollowupParams,
    goals: &PreparedInputGoals,
    envelope: &desk_agent_protocol::data_lineage::DataEnvelope,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<bool, AgentError> {
    if let Some(goal) = &goals.opened_goal {
        crate::agent_goal_store::insert_on(db, goal)
            .await
            .map_err(|error| internal(format!("insert opened goal: {error}")))?;
        let mut opened = GoalLedgerEvent::new(
            goal,
            AgentRunEventKind::GoalOpened,
            goals.goal_event_seq,
            params.created_at.clone(),
        )
        .map_err(|error| internal(format!("create goal opening event: {error:?}")))?;
        opened
            .event
            .source_envelope_ids
            .push(envelope.envelope_id.clone());
        opened
            .validate_for(goal)
            .map_err(|error| internal(format!("validate goal opening event: {error:?}")))?;
        agent_run_event::ActiveModel {
            event_id: Set(opened.event.event_id.clone()),
            run_id: Set(opened.event.run_id.clone()),
            event_seq: Set(to_i64("goal_event_seq", opened.event.event_seq)?),
            input_revision: Set(to_i64("goal_input_revision", opened.event.input_revision)?),
            kind: Set(opened.event.kind.as_str().into()),
            correlation_id: Set(opened.event.correlation_id.clone()),
            input_seq: Set(None),
            actor_id: Set(Some(params.actor_id.clone())),
            source_envelope_ids_json: Set(serde_json::to_string(&opened.event.source_envelope_ids)
                .map_err(|error| internal(format!("encode goal source envelopes: {error}")))?),
            result_envelope_ids_json: Set("[]".into()),
            payload_json: Set(serde_json::to_string(&opened)
                .map_err(|error| internal(format!("encode goal opening event: {error}")))?),
            payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .map_err(|error| internal(format!("append goal opening event: {error}")))?;
    }
    if let Some((goal, (prior_version, prior_epoch))) = &goals.revised_goal {
        if !crate::agent_goal_store::replace_on(db, goal, *prior_version, *prior_epoch, None, None)
            .await
            .map_err(|error| internal(format!("save revised goal: {error}")))?
        {
            return Ok(false);
        }
        let mut revised = GoalLedgerEvent::new(
            goal,
            AgentRunEventKind::GoalInputReceived,
            goals.goal_event_seq,
            params.created_at.clone(),
        )
        .map_err(|error| internal(format!("create goal revision event: {error:?}")))?;
        revised
            .event
            .source_envelope_ids
            .push(envelope.envelope_id.clone());
        revised
            .validate_for(goal)
            .map_err(|error| internal(format!("validate goal revision event: {error:?}")))?;
        agent_run_event::ActiveModel {
            event_id: Set(revised.event.event_id.clone()),
            run_id: Set(revised.event.run_id.clone()),
            event_seq: Set(to_i64("goal_event_seq", revised.event.event_seq)?),
            input_revision: Set(to_i64("goal_input_revision", revised.event.input_revision)?),
            kind: Set(revised.event.kind.as_str().into()),
            correlation_id: Set(revised.event.correlation_id.clone()),
            input_seq: Set(None),
            actor_id: Set(Some(params.actor_id.clone())),
            source_envelope_ids_json: Set(serde_json::to_string(
                &revised.event.source_envelope_ids,
            )
            .map_err(|error| internal(format!("encode goal revision source: {error}")))?),
            result_envelope_ids_json: Set("[]".into()),
            payload_json: Set(serde_json::to_string(&revised)
                .map_err(|error| internal(format!("encode goal revision event: {error}")))?),
            payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .map_err(|error| internal(format!("append goal revision event: {error}")))?;
    }
    if let Some(decision) = &goals.closed_request {
        agent_run_event::ActiveModel {
            event_id: Set(decision.event.event_id.clone()),
            run_id: Set(decision.event.run_id.clone()),
            event_seq: Set(to_i64("goal_open_decision_seq", decision.event.event_seq)?),
            input_revision: Set(to_i64(
                "goal_open_input_revision",
                decision.event.input_revision,
            )?),
            kind: Set(decision.event.kind.as_str().into()),
            correlation_id: Set(decision.event.correlation_id.clone()),
            input_seq: Set(None),
            actor_id: Set(Some(params.actor_id.clone())),
            source_envelope_ids_json: Set("[]".into()),
            result_envelope_ids_json: Set("[]".into()),
            payload_json: Set(serde_json::to_string(decision)
                .map_err(|error| internal(format!("encode goal request decision: {error}")))?),
            payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .map_err(|error| internal(format!("append goal request decision: {error}")))?;
    }
    Ok(true)
}

enum ExplicitSkillAdmission {
    Applied,
    SourceRejected,
}

fn explicit_skill_error(
    code: desk_utils::error::DeskErrorCode,
    message: impl Into<String>,
) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: false,
        error_code: Some(code.code()),
    }
}

async fn admit_explicit_skills_on<C: crate::config::ConfigConnection>(
    db: &C,
    actor_id: &str,
    skills: &mut desk_diagnose_core::skills::SkillState,
    input_revision: u64,
    invocations: &[desk_agent_protocol::ai_agent::ExplicitSkillInvocation],
    owner_sourced: bool,
    queued_activation: bool,
) -> Result<ExplicitSkillAdmission, AgentError> {
    use desk_diagnose_core::skills::{ExplicitSkillError, SkillCatalogRequest};
    use desk_utils::error::DeskErrorCode;

    if invocations.is_empty() {
        return Ok(ExplicitSkillAdmission::Applied);
    }
    if !owner_sourced
        && invocations
            .iter()
            .any(|s| s.skill_ref.starts_with("personal/"))
    {
        return if queued_activation {
            Ok(ExplicitSkillAdmission::SourceRejected)
        } else {
            Err(explicit_skill_error(
                DeskErrorCode::INVALID_PARAMS,
                "external subscription inputs cannot invoke personal skills",
            ))
        };
    }
    let request = SkillCatalogRequest {
        include_personal: owner_sourced,
        loaded: Vec::new(),
    };
    let catalog =
        desk_diagnose_core::future::boxed(|| crate::agent_skills::catalog(db, actor_id, &request))
            .await
            .map_err(|error| internal(format!("skill catalog unavailable: {error}")))?;
    match skills.activate_explicit(input_revision, invocations, &catalog) {
        Ok(_) => Ok(ExplicitSkillAdmission::Applied),
        Err(ExplicitSkillError::Unavailable(_)) if queued_activation => {
            Ok(ExplicitSkillAdmission::SourceRejected)
        }
        Err(ExplicitSkillError::Unavailable(skill_ref)) => Err(explicit_skill_error(
            DeskErrorCode::INVALID_PARAMS,
            format!("skill is unavailable or not user-invocable: {skill_ref}"),
        )),
        Err(ExplicitSkillError::Invalid(message)) => {
            Err(explicit_skill_error(DeskErrorCode::INVALID_PARAMS, message))
        }
        Err(ExplicitSkillError::BudgetExceeded) => Err(explicit_skill_error(
            DeskErrorCode::AI_CONTEXT_LIMIT_EXCEEDED,
            "explicit skill content exceeds the per-session skill budget",
        )),
    }
}

pub(crate) async fn explicit_skills_available(
    db: &DatabaseConnection,
    actor_id: &str,
    owner_sourced: bool,
    invocations: &[desk_agent_protocol::ai_agent::ExplicitSkillInvocation],
) -> Result<bool, AgentError> {
    if invocations.is_empty() {
        return Ok(true);
    }
    let mut skills = desk_diagnose_core::skills::SkillState::default();
    match admit_explicit_skills_on(
        db,
        actor_id,
        &mut skills,
        0,
        invocations,
        owner_sourced,
        true,
    )
    .await
    {
        Ok(ExplicitSkillAdmission::Applied) => Ok(true),
        Ok(ExplicitSkillAdmission::SourceRejected) => Ok(false),
        Err(error)
            if error.error_code
                == Some(desk_utils::error::DeskErrorCode::AI_CONTEXT_LIMIT_EXCEEDED.code()) =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

async fn check_promotion_on(
    txn: &DatabaseTransaction,
    actor: &str,
    frozen: &FrozenRequestInput,
) -> Result<(), AgentError> {
    let config = crate::model_provider::load(txn)
        .await
        .map_err(|_| internal("load model for queued input"))?;
    if config.destination_identity().as_ref().ok() != Some(&frozen.destination) {
        return Err(internal("queued input model destination changed"));
    }
    if !crate::issue_connections::permits_issues(txn, actor, &frozen.reads.external_issues)
        .await
        .map_err(|_| internal("load issue connections for queued input"))?
    {
        return Err(internal("queued input issue access changed"));
    }
    Ok(())
}

fn check_queue_intent(
    params: &AppendUserFollowupParams,
    ask: &desk_agent_protocol::ai_agent::AiAgentAsk,
) -> Result<(), AgentError> {
    if ask.conversation_id.as_deref().map(str::trim) != params.client_conversation_id.as_deref()
        || ask.client_timezone != params.client_timezone
        || ask.temporary_conversation != params.temporary_conversation
        || ask.upload_ids != params.upload_ids
        || ask.explicit_skills != params.explicit_skills
        || ask.device_uploads != params.device_upload_inputs
    {
        return Err(internal("queued agent conversation intent changed"));
    }
    Ok(())
}

fn validate_append_params(params: &AppendUserFollowupParams) -> Result<(), AgentError> {
    desk_agent_protocol::ai_agent::validate_target_refs(
        params.target_refs.iter().map(String::as_str),
    )
    .map_err(internal)?;
    if !params.device_id.is_empty() && !params.target_refs.is_empty() {
        return Err(internal(
            "device-bound input cannot select personal conversation targets",
        ));
    }
    if params.device_id.is_empty() {
        if params.actor_id != crate::control_authorizer::SINGLE_ACCOUNT_USER_ID.to_string()
            || params
                .read_context
                .as_ref()
                .is_some_and(|selection| !selection.is_selectable_input())
        {
            return Err(internal(
                "targetless input requires an owner without device context",
            ));
        }
        desk_diagnose_core::agent_policy::validate_targetless_turn(
            &params.actor_id,
            &params.run_id,
            params.client_conversation_id.as_deref(),
            &params.current_scope,
            desk_diagnose_core::agent_policy::TargetlessEntry::WorkInput,
        )
        .map_err(internal)?;
        if let Some(selection) = &params.read_context {
            let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry_ref();
            if selection.expires_at != params.current_scope.expires_at
                || selection.tool_names.iter().any(|name| {
                    registry.capability_for_tool(name).is_none_or(|capability| {
                        !selection.is_selected_object_tool(name)
                            && !params
                                .current_scope
                                .granted
                                .contains(&capability.required_capability)
                    })
                })
            {
                return Err(internal(
                    "targetless read context exceeds its original scope",
                ));
            }
        }
    }
    if let Some(selection) = &params.read_context {
        selection.validate()?;
    }
    if params.surface != AgentSessionSurface::AiAgent {
        return Err(internal("user follow-up ledger is AI Agent only"));
    }
    desk_agent_data_store::upload_store::validate_upload_count(&params.upload_ids)?;
    desk_agent_protocol::ai_agent::validate_explicit_skills(&params.explicit_skills)
        .map_err(internal)?;
    if !params.device_upload_inputs.is_empty() {
        desk_agent_protocol::ai_agent::validate_device_uploads(&params.device_upload_inputs)
            .map_err(|message| AgentError {
                kind: AgentErrorKind::InvalidInput,
                message: message.into(),
                retryable: false,
                safe_for_model: true,
                error_code: Some(desk_utils::error::DeskErrorCode::INVALID_PARAMS.code()),
            })?;
        if !params
            .client_conversation_id
            .as_deref()
            .is_some_and(desk_diagnose_core::conversation_key::is_valid_client_conversation_id)
        {
            return Err(AgentError {
                kind: AgentErrorKind::InvalidInput,
                message: "Device uploads require a valid client conversation id".into(),
                retryable: false,
                safe_for_model: true,
                error_code: Some(desk_utils::error::DeskErrorCode::INVALID_PARAMS.code()),
            });
        }
    }
    if params.message.role != ChatRole::User
        || params.message.text.trim().is_empty()
        || !params.message.tool_calls.is_empty()
        || params.message.tool_call_id.is_some()
    {
        return Err(internal("invalid user follow-up message"));
    }
    let envelope = params
        .message
        .data_envelope
        .as_ref()
        .ok_or_else(|| internal("user follow-up message has no DataEnvelope"))?;
    envelope
        .validate()
        .map_err(|error| internal(format!("invalid user follow-up DataEnvelope: {error}")))?;
    for (name, value) in [
        ("event_id", params.event_id.as_str()),
        ("run_id", params.run_id.as_str()),
        ("actor_id", params.actor_id.as_str()),
    ]
    .into_iter()
    .chain((!params.device_id.is_empty()).then_some(("device_id", params.device_id.as_str())))
    {
        if value.trim().is_empty() || value.len() > 256 {
            return Err(internal(format!("invalid {name}")));
        }
    }
    parse_time(&params.created_at)?;
    Ok(())
}

pub(crate) async fn resolve_targets_on(
    txn: &DatabaseTransaction,
    references: &[String],
) -> Result<Vec<AgentInputTarget>, AgentError> {
    let ids = eligible_request_device_ids(txn, references).await?;
    if ids.len() != references.len() {
        return Err(internal("selected agent device is unavailable"));
    }
    Ok(references
        .iter()
        .map(|reference| AgentInputTarget {
            reference: reference.clone(),
            device_id: reference.clone(),
            member_generation: None,
        })
        .collect())
}

pub(crate) async fn eligible_request_device_ids<C: sea_orm::ConnectionTrait>(
    db: &C,
    references: &[String],
) -> Result<std::collections::HashSet<String>, AgentError> {
    use crate::entity::{device_code, host_remote_access_state};
    use sea_orm::QueryTrait;
    let locked = host_remote_access_state::Entity::find()
        .select_only()
        .column(host_remote_access_state::Column::ClientId)
        .filter(host_remote_access_state::Column::Locked.eq(true));
    Ok(device_code::Entity::find()
        .select_only()
        .column(device_code::Column::ClientId)
        .filter(device_code::Column::ClientId.is_in(references.iter().cloned()))
        .filter(device_code::Column::ClientId.not_in_subquery(locked.into_query()))
        .into_tuple::<String>()
        .all(db)
        .await
        .map_err(|_| internal("agent device directory unavailable"))?
        .into_iter()
        .collect())
}

fn ack_from_existing(
    row: &agent_run_event::Model,
    params: &AppendUserFollowupParams,
    session: &PersistedAgentSession,
) -> Result<UserFollowupAck, AgentError> {
    input_context::validate_replay(row, params, session)?;
    if row.run_id != params.run_id
        || row.actor_id.as_deref() != Some(params.actor_id.as_str())
        || row.kind != AgentRunEventKind::UserFollowup.as_str()
    {
        return Err(internal("user follow-up event id collision"));
    }
    let input_seq = to_u64(
        "input_seq",
        row.input_seq
            .ok_or_else(|| internal("persisted user follow-up has no input_seq"))?,
    )?;
    Ok(UserFollowupAck {
        event_id: row.event_id.clone(),
        event_seq: to_u64("event_seq", row.event_seq)?,
        input_seq,
        input_revision: to_u64("input_revision", row.input_revision)?,
        newly_appended: false,
        already_handled: session.handled_input_seq >= input_seq
            || session.conversation.iter().any(|m| {
                m.message_id == params.message.message_id && m.superseded_collaboration().is_some()
            }),
        main_request_id: None,
    })
}

fn parse_time(raw: &str) -> Result<sea_orm::prelude::DateTimeUtc, AgentError> {
    desk_utils::datetime::parse_rfc3339(raw)
        .map(desk_agent_data_store::datetime::to_database)
        .map_err(|_| internal("invalid user follow-up timestamp"))
}

fn to_i64(field: &str, value: u64) -> Result<i64, AgentError> {
    i64::try_from(value).map_err(|_| internal(format!("{field} exhausted")))
}

fn to_u64(field: &str, value: i64) -> Result<u64, AgentError> {
    u64::try_from(value).map_err(|_| internal(format!("persisted {field} is negative")))
}

fn internal(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::Internal,
        message: message.into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    }
}

fn transport(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::TransportError,
        message: message.into(),
        retryable: true,
        safe_for_model: false,
        error_code: None,
    }
}

pub(super) async fn record_goal_reply_on(
    txn: &DatabaseTransaction,
    session: &mut PersistedAgentSession,
    goal: &mut GoalRun,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), sea_orm::DbErr> {
    let msg = desk_diagnose_core::owner_question::directed_goal_reply(session)
        .ok_or_else(|| sea_orm::DbErr::Custom("Missing goal reply".into()))?;
    let id = format!("input-{}", msg.message_id);
    let owner = msg.clone();
    let event = desk_diagnose_core::owner_question::begin_goal_reply(
        session,
        goal,
        id,
        now.timestamp_millis() as u64,
        now.to_rfc3339(),
    )
    .map_err(|e| sea_orm::DbErr::Custom(e.message))?;
    let work = session.agent_role.workbench_request_id().map(str::to_owned);
    desk_diagnose_core::future::send_phase(|| {
        super::agent_subagent_store::initialize_input_group_on(
            txn,
            session,
            owner,
            None,
            None,
            now.timestamp_millis(),
            desk_diagnose_core::subagent::creation::AcceptedOwnerSource {
                targets: &event.targets,
                main_request_id: work.as_deref(),
            },
        )
    })
    .await?;
    if !insert_input_event_on(txn, &event, None, now)
        .await
        .map_err(|e| sea_orm::DbErr::Custom(e.message))?
    {
        return Err(sea_orm::DbErr::Custom("Conflicting goal reply".into()));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    mod secrets;
    mod steering_stop;
    mod uploads;
    use super::*;
    use desk_agent_protocol::data_lineage::DestinationIdentity;
    use desk_agent_protocol::data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance, RetentionBoundary,
        Sensitivity,
    };
    use sea_orm::EntityTrait;
    use sha2::{Digest, Sha256};

    fn owner_actor() -> String {
        crate::control_authorizer::SINGLE_ACCOUNT_USER_ID.to_string()
    }

    fn scope() -> AgentScope {
        AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: Some("test-read-only".into()),
        }
    }

    fn params(event_id: &str, message_id: &str, text: &str) -> AppendUserFollowupParams {
        let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
        let envelope = DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: format!("envelope-{message_id}"),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("session-message-{message_id}"),
                sha256: digest.clone(),
                size_bytes: text.len() as u64,
                media_type: "text/plain;charset=utf-8".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "ai-agent-user".into(),
                source_tool_name: "send-message".into(),
                source_object_id: Some(message_id.into()),
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::UserContent,
            allowed_destinations: vec![DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            }],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: false,
            },
        };
        let mut message = ChatMessage::text(message_id, ChatRole::User, text);
        message.data_envelope = Some(envelope);
        AppendUserFollowupParams {
            target_refs: Vec::new(),
            client_timezone: "UTC".into(),
            temporary_conversation: None,
            event_id: event_id.into(),
            run_id: "run-1".into(),
            client_conversation_id: Some("client-run-1".into()),
            actor_id: owner_actor(),
            device_id: "device-1".into(),
            surface: AgentSessionSurface::AiAgent,
            policy_revision: 0,
            current_scope: scope(),
            read_context: None,
            message,
            created_at: "2026-08-25T00:00:00Z".into(),
            entered_secret_refs: Vec::new(),
            upload_ids: Vec::new(),
            explicit_skills: Vec::new(),
            device_upload_inputs: Vec::new(),
            verified_device_uploads: Vec::new(),
        }
    }

    pub(crate) fn goal_input(
        event_id: &str,
        message_id: &str,
        text: &str,
    ) -> AppendUserFollowupParams {
        AppendUserFollowupParams {
            policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
            ..params(event_id, message_id, text)
        }
    }

    async fn file_db(path: &std::path::Path) -> DatabaseConnection {
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let db = crate::config::test_support::Database::connect(&url)
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        db
    }

    #[tokio::test]
    async fn selected_command_decision_keeps_the_personal_session_and_rechecks_the_device() {
        verify_selected_command_device(false, false).await;
    }

    /// An owner approval whose command no longer passes the device's current
    /// policy is recorded as a system refusal the model sees; nothing is
    /// granted and the card does not stay pending.
    #[tokio::test]
    async fn approving_a_command_whose_policy_changed_records_a_system_refusal() {
        verify_selected_command_device(false, true).await;
    }

    #[tokio::test]
    async fn device_roster_removal_fences_an_approved_command_resume() {
        verify_selected_command_device(true, false).await;
    }

    async fn verify_selected_command_device(managed: bool, policy_changed: bool) {
        use crate::agent_session_store::{SignalAgentSessionStore, permission_resume};
        use crate::controller::ai_agent_session::{AiAgentDeviceRosterBody, update_roster};
        use desk_diagnose_core::{
            ai_agent::ai_agent_provider_registry,
            capability_availability::CapabilityAvailability,
            chat::ToolCall,
            command_confirmation::test_policy,
            conversation_key::{AgentConversationScope, derive_agent_conversation_key},
            dynamic_run::{
                PermissionDecisionItem, PermissionItemDecision, PermissionRequestState,
                PermissionRequestedEvent,
            },
            permission_grant::PermissionGrantIssuanceContext,
            permission_tools::{REQUEST_CAPABILITY_GRANTS_TOOL_NAME, build_permission_request},
            seam::{ClaimTurnParams, SessionSeam},
            session::{TriggerOrigin, TurnState},
        };

        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        crate::device_code_store::get_or_create(&db, "device-1")
            .await
            .unwrap();
        let now = desk_agent_data_store::datetime::utc_now();
        let mut input = params("command-input", "command-user", "Check disk space");
        input.device_id.clear();
        input.target_refs = vec!["device-1".into()];
        input.policy_revision = desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
        input.created_at = now.to_rfc3339();
        input.run_id = derive_agent_conversation_key(
            &input.actor_id,
            AgentConversationScope::Personal,
            input.client_conversation_id.as_deref().unwrap(),
        );
        let roster = |expected_revision, target_refs| AiAgentDeviceRosterBody {
            conversation: input.client_conversation_id.clone().unwrap(),
            expected_revision,
            target_refs,
        };
        if managed {
            update_roster(&db, &roster(0, input.target_refs.clone()))
                .await
                .unwrap();
        }
        let admitted = SignalAgentRunEventStore::new(db.clone())
            .append_user_followup(&input)
            .await
            .unwrap();
        let sessions = SignalAgentSessionStore::new(db.clone())
            .with_client_metadata(
                input.client_conversation_id.clone(),
                AgentSessionSurface::AiAgent,
            )
            .with_expected_input_revision(admitted.input_revision);
        let mut claim = ClaimTurnParams {
            conversation_id: input.run_id.clone(),
            actor_id: input.actor_id.clone(),
            device_id: String::new(),
            policy_revision: input.policy_revision,
            current_pdp_scope: input.current_scope.clone(),
            turn_id: "selected-command-turn".into(),
            request_id: None,
            connection_id: None,
            trigger_origin: TriggerOrigin::User,
            now: input.created_at.clone(),
        };
        let mut session = sessions.claim_turn(claim.clone()).await.unwrap();
        let mut policy = test_policy();
        policy.actor_id = input.actor_id.clone();
        let registry = ai_agent_provider_registry().with_command_policy(policy.clone());
        let request = build_permission_request(
            &ToolCall {
                id: "propose".into(),
                name: REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
                arguments_json:
                    serde_json::json!({"items":[{"item_id":"command","tool_name":"command_run",
                    "exact_input":{"schema_version":2,"shell":"bash","command":"df -h","timeout_ms":1000},
                    "reason":"Check available disk space"}]})
                    .to_string(),
            },
            &registry,
            "selected-command".into(),
            admitted.input_revision,
            input.created_at.clone(),
        )
        .unwrap();
        session.add_permission_request(request.clone()).unwrap();
        session.last_event_seq += 1;
        let event = PermissionRequestedEvent {
            approval_mode_revision: None,
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "selected-command-event".into(),
                run_id: input.run_id.clone(),
                event_seq: session.last_event_seq,
                input_revision: admitted.input_revision,
                kind: AgentRunEventKind::PermissionRequested,
                correlation_id: Some(request.request_id.clone()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: input.created_at.clone(),
            },
            request,
        };
        sessions
            .save_permission_request(&mut session, &event)
            .await
            .unwrap();
        session.finish_turn(TurnState::Idle, input.created_at.clone());
        sessions.save(&mut session).await.unwrap();

        if !managed {
            use crate::agent_approval_store as approvals;
            use crate::config::ConfigConnection;
            use desk_agent_protocol::ai_agent::approval_mode::{
                AgentApprovalMode, UpdateAgentApprovalMode,
            };
            use desk_diagnose_core::approval_delegation::{
                ApprovalDelegationAuditEvent, ApprovalDelegationAuthority,
            };
            let ms = now.timestamp_millis() as u64;
            approvals::discover_default_review_roots(&db, 0, 64, ms)
                .await
                .unwrap();
            assert!(
                approvals::load_latest_for_subject(&db, &input.run_id, &input.actor_id, "")
                    .await
                    .unwrap()
                    .is_none()
            );
            db.config_context()
                .update::<_, sea_orm::DbErr, _>(|file| {
                    file.approval_gateway.gateway.base_url = Some("http://127.0.0.1:1".into());
                    file.approval_gateway.gateway.model = Some("reviewer".into());
                    file.approval_gateway.gateway.api_key = Some("test-key".into());
                    file.approval_gateway.gateway.wire_protocol = Some(
                        desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
                    );
                    Ok(Some(()))
                })
                .await
                .unwrap();
            for _ in 0..2 {
                approvals::discover_default_review_roots(&db, 0, 64, ms)
                    .await
                    .unwrap();
            }
            let delegation =
                approvals::load_latest_for_subject(&db, &input.run_id, &input.actor_id, "")
                    .await
                    .unwrap()
                    .unwrap();
            assert!(matches!(
                delegation.issued_by,
                ApprovalDelegationAuthority::HostDefault { .. }
            ));
            let audits = agent_run_event::Entity::find()
                .filter(agent_run_event::Column::RunId.eq(&input.run_id))
                .filter(
                    agent_run_event::Column::Kind
                        .eq(AgentRunEventKind::ApprovalDelegationOpened.as_str()),
                )
                .all(&db)
                .await
                .unwrap();
            assert_eq!(audits.len(), 1);
            let audit: ApprovalDelegationAuditEvent =
                serde_json::from_str(&audits[0].payload_json).unwrap();
            audit.validate_for(&delegation).unwrap();
            let pending = approvals::pending_permission_reviews(&db, 0, 64, ms)
                .await
                .unwrap()
                .0;
            let selected = pending
                .iter()
                .find(|row| row.request_id == event.request.request_id)
                .unwrap();
            assert!(selected.device_id.is_empty());
            assert_eq!(selected.target_device_id, "device-1");
            let candidates = approvals::prepare_permission_review_batch(
                &db,
                &input.run_id,
                &input.actor_id,
                "",
                &event.request.request_id,
                desk_diagnose_core::approval_review::PendingRequestKind::Permission,
                &registry,
                desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner,
                1,
                ms,
            )
            .await
            .unwrap();
            assert_eq!(candidates.len(), 1);
            assert!(candidates[0].device_id.is_empty());
            db.config_context()
                .update::<_, sea_orm::DbErr, _>(|file| {
                    file.approval_gateway.enabled = false;
                    Ok(Some(()))
                })
                .await
                .unwrap();
            assert!(
                approvals::load_latest_for_subject(&db, &input.run_id, &input.actor_id, "")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                approvals::pending_permission_reviews(&db, 0, 64, ms)
                    .await
                    .unwrap()
                    .0
                    .is_empty()
            );
            assert!(
                crate::agent_owner_attention::list_goal_attention(&db, &input.actor_id, ms)
                    .await
                    .unwrap()
                    .iter()
                    .any(|item| item.request_id.as_deref() == Some(&event.request.request_id))
            );
            db.config_context()
                .update::<_, sea_orm::DbErr, _>(|file| {
                    file.approval_gateway.enabled = true;
                    Ok(Some(()))
                })
                .await
                .unwrap();

            assert!(
                approvals::save_preference(
                    &db,
                    &input.actor_id,
                    UpdateAgentApprovalMode {
                        session: input.run_id.clone(),
                        expected_revision: 1,
                        mode: AgentApprovalMode::Manual,
                        no_review_confirmation_id: None,
                    }
                )
                .await
                .unwrap()
                .is_some()
            );
            assert!(
                approvals::pending_permission_reviews(&db, 0, 64, ms)
                    .await
                    .unwrap()
                    .0
                    .is_empty()
            );
        }

        let item = &event.request.items[0];
        let capability = registry.capability_for_tool(&item.tool_name).unwrap();
        let inventory = [CapabilityAvailability {
            provider_id: item.provider_id.clone(),
            capability_id: capability.wire.capability_id.clone(),
            tool_name: item.tool_name.clone(),
            compiled: true,
            enabled: true,
            connected: true,
            ready: true,
            reason: None,
        }];
        let decide =
            |registry| {
                sessions.decide_permission_request(
            &input.run_id, &input.actor_id, "", &event.request.request_id,
            vec![PermissionDecisionItem {
                item_id: item.item_id.clone(),
                decision: PermissionItemDecision::Approve {
                    resource_scope: item.resource_scope.clone(),
                    operation_scope: item.operation_scope.clone(),
                    export_destinations: vec![],
                    max_uses: 1,
                },
            }],
            PermissionGrantIssuanceContext {
                surface: desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner,
                registry,
                inventory: &inventory,
                readiness_revision: 1,
                now_unix_ms: now.timestamp_millis() as u64,
                implicit_fresh_object_refs: &[],
            },
            &input.created_at,
        )
            };
        if policy_changed {
            policy.target_device_id = "other".into();
            let changed = registry.clone().with_command_policy(policy);
            assert_eq!(
                decide(&changed).await.unwrap().state,
                PermissionRequestState::Denied
            );
            let grants = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
                .list_for_subject(&input.run_id, &input.actor_id, "device-1")
                .await
                .unwrap();
            assert!(grants.is_empty());
            return;
        }
        assert_eq!(
            decide(&registry).await.unwrap().state,
            PermissionRequestState::Approved
        );
        let candidates = sessions.permission_resume_candidates(0, 1).await.unwrap();
        let pending = sessions
            .pending_permission_resume(&candidates[0], now)
            .await
            .unwrap()
            .unwrap();
        assert!(pending.device_id.is_empty());
        let grants = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
            .list_for_subject(&input.run_id, &input.actor_id, "device-1")
            .await
            .unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].run_id, input.run_id);
        assert_eq!(grants[0].target_device_id, "device-1");

        claim.turn_id = permission_resume::turn_id(&input.run_id, &event.request.request_id);
        claim.trigger_origin = TriggerOrigin::PermissionDecision;
        let unbound = sessions.clone().with_permission_resume(
            event.request.request_id.clone(),
            pending.version,
            Vec::new(),
        );
        assert!(unbound.claim_turn(claim.clone()).await.is_err());
        let resume = sessions.with_permission_resume(
            event.request.request_id.clone(),
            pending.version,
            grants,
        );
        if managed {
            update_roster(&db, &roster(1, vec![])).await.unwrap();
            update_roster(&db, &roster(2, input.target_refs.clone()))
                .await
                .unwrap();
            assert!(matches!(
                resume.claim_turn(claim).await,
                Err(desk_diagnose_core::seam::ClaimError::Busy)
            ));
            assert!(
                resume
                    .permission_resume_candidates(0, 1)
                    .await
                    .unwrap()
                    .is_empty()
            );
            return;
        }
        use crate::entity::device_code;
        device_code::Entity::delete_many()
            .filter(device_code::Column::ClientId.eq("device-1"))
            .exec(&db)
            .await
            .unwrap();
        assert!(resume.claim_turn(claim).await.is_err());
    }

    #[tokio::test]
    async fn personal_input_freezes_selected_devices_and_replays_without_reresolving() {
        verify_personal_device_selection(false).await;
    }

    #[tokio::test]
    async fn coordinator_device_roster_removal_is_not_reversed_by_rejoining() {
        verify_personal_device_selection(true).await;
    }

    async fn verify_personal_device_selection(managed: bool) {
        use crate::controller::ai_agent_session::{AiAgentDeviceRosterBody, update_roster};
        use desk_diagnose_core::conversation_key::{
            AgentConversationScope, derive_agent_conversation_key,
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("roster.sqlite");
        let db = if managed {
            file_db(&path).await
        } else {
            let db = crate::config::test_support::Database::connect("sqlite::memory:")
                .await
                .unwrap();
            crate::db::initialize_schema(&db).await.unwrap();
            db
        };
        for reference in ["mac", "linux"] {
            crate::device_code_store::get_or_create(&db, reference)
                .await
                .unwrap();
        }
        let store = SignalAgentRunEventStore::new(db.clone());
        let mut first = params("first-event", "first-input", "Compare these two devices");
        first.device_id.clear();
        first.policy_revision = desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
        first.run_id = derive_agent_conversation_key(
            &first.actor_id,
            AgentConversationScope::Personal,
            first.client_conversation_id.as_deref().unwrap(),
        );
        first.target_refs = vec!["mac".into(), "linux".into()];
        first.created_at = desk_utils::datetime::rfc3339(jiff::Timestamp::now());
        let roster = |expected_revision, target_refs| AiAgentDeviceRosterBody {
            conversation: first.client_conversation_id.clone().unwrap(),
            expected_revision,
            target_refs,
        };
        if managed {
            let result = update_roster(&db, &roster(0, first.target_refs.clone()))
                .await
                .unwrap();
            assert_eq!(result.session_id, first.run_id);
            assert_eq!(result.revision, 1);
        }
        let receipt = store.append_user_followup(&first).await.unwrap();
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(&first.run_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let current = input_context::decode_session(&row, InputSubject::from(&first)).unwrap();
        assert!(current.has_admitted_personal_input());
        assert!(current.admits_agent_device("mac"));
        assert!(current.admits_agent_device("linux"));

        if managed {
            use desk_agent_data_store::device_roster;

            use desk_diagnose_core::{
                chat::{ChatMessage, ToolCall, ToolCallRef},
                seam::{ClaimTurnParams, SessionSeam},
                session::{TriggerOrigin, TurnState},
                subagent::tools,
            };
            let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
                .with_client_metadata(
                    first.client_conversation_id.clone(),
                    AgentSessionSurface::AiAgent,
                )
                .with_expected_input_revision(receipt.input_revision);
            let turn = ClaimTurnParams {
                conversation_id: first.run_id.clone(),
                actor_id: first.actor_id.clone(),
                device_id: String::new(),
                turn_id: "personal-parent-turn".into(),
                request_id: None,
                connection_id: None,
                policy_revision: first.policy_revision,
                current_pdp_scope: first.current_scope.clone(),
                now: first.created_at.clone(),
                trigger_origin: TriggerOrigin::User,
            };
            let mut parent = sessions.claim_turn(turn.clone()).await.unwrap();
            let workers = crate::agent_subagent_store::SubAgentStore::new(db.clone());
            // Commit one model tool call in `session`'s current turn and run it.
            let run_tool = async |session: &mut PersistedAgentSession,
                                  id: &str,
                                  name: &str,
                                  arguments: serde_json::Value,
                                  sessions: &crate::agent_session_store::SignalAgentSessionStore| {
                let call = ToolCall {
                    id: format!("call-{id}"),
                    name: name.into(),
                    arguments_json: arguments.to_string(),
                };
                let mut caller = ChatMessage::agent_tool_calls(
                    format!("caller-{id}"),
                    "Use the subagent tool",
                    vec![ToolCallRef {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments_json: call.arguments_json.clone(),
                    }],
                )
                .with_turn_id(session.current_turn_id.clone().unwrap());
                caller.data_envelope = Some(
                    desk_diagnose_core::subagent::projection::envelope(
                        &caller.message_id,
                        &caller.text,
                        "model-output",
                        std::slice::from_ref(
                            session
                                .authorization_requirement()
                                .unwrap()
                                .data_envelope
                                .as_ref()
                                .unwrap(),
                        ),
                    )
                    .unwrap(),
                );
                session.conversation.push(caller);
                sessions.save(session).await.unwrap();
                let operation = tools::parse_observed(
                    session,
                    &call,
                    &desk_diagnose_core::model_observability::tool::ToolObservation::default(),
                )
                .unwrap();
                workers
                    .execute_tool(
                        session,
                        &call,
                        operation,
                        id,
                        &desk_diagnose_core::model_observability::tool::ToolObservation::default(),
                    )
                    .await
                    .unwrap()
                    .payload
            };
            let created = run_tool(
                &mut parent,
                "personal-worker",
                desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
                serde_json::json!({"operation":"create","name":"Issue investigation","instructions":"Compare devices"}),
                &sessions,
            )
            .await;
            run_tool(
                &mut parent,
                "personal-task",
                desk_agent_protocol::tool_names::SUBAGENT_MANAGE_TASK,
                serde_json::json!({"operation":"assign","subagent_id":created["subagent_id"],
                    "title":"Compare macOS and Linux","details":"Compare both devices",
                    "acceptance_criteria":["Report per-device observations"]}),
                &sessions,
            )
            .await;
            parent.finish_turn(
                TurnState::Idle,
                desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            );
            sessions.save(&mut parent).await.unwrap();
            let (candidates, _) = workers.mailbox_candidates(0, 8).await.unwrap();
            let [candidate]: [_; 1] = candidates.try_into().unwrap();
            let claim = ClaimTurnParams {
                conversation_id: candidate.session.conversation_id.clone(),
                turn_id: "personal-worker-turn".into(),
                trigger_origin: TriggerOrigin::SubAgentMailbox,
                now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                ..turn
            };
            let crate::agent_subagent_store::MailboxClaimOutcome::Claimed(claimed) =
                workers.claim_mailbox_turn(&claim, false).await.unwrap()
            else {
                panic!("a personal subagent claims without a bound device");
            };
            let mut worker = claimed.session;
            assert_eq!(worker.agent_request_targets().unwrap().len(), 2);
            let child_sessions =
                crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
                    .with_client_metadata(None, AgentSessionSurface::AiAgent);
            // The loop ends the turn after the wait is recorded.
            let wait_for_mac = async |worker: &mut PersistedAgentSession, receipt_id: &str| {
                let receipt = run_tool(
                    worker,
                    receipt_id,
                    desk_agent_protocol::tool_names::SUBAGENT_WAIT_DEVICE,
                    serde_json::json!({"target_ref":"mac"}),
                    &child_sessions,
                )
                .await;
                assert_eq!(receipt["status"], "waiting");
                worker.finish_turn(
                    TurnState::Idle,
                    desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                );
                child_sessions.save(worker).await.unwrap();
            };
            wait_for_mac(&mut worker, "wait-for-mac").await;
            let (candidates, _) = workers.mailbox_candidates(0, 8).await.unwrap();
            let [candidate]: [_; 1] = candidates.try_into().unwrap();
            assert!(!candidate.has_input);
            assert_eq!(candidate.waiting_device.as_deref(), Some("mac"));
            let resume = |turn_id: &str| ClaimTurnParams {
                turn_id: turn_id.into(),
                now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                ..claim.clone()
            };
            // The wait continues until its device is ready.
            assert!(matches!(
                workers
                    .claim_mailbox_turn(&resume("personal-worker-early"), false)
                    .await
                    .unwrap(),
                crate::agent_subagent_store::MailboxClaimOutcome::Idle
            ));
            let crate::agent_subagent_store::MailboxClaimOutcome::Claimed(claimed) = workers
                .claim_mailbox_turn(&resume("personal-worker-after-wait"), true)
                .await
                .unwrap()
            else {
                panic!("a ready device resumes the subagent");
            };
            let resumed = claimed.session;
            assert_eq!(resumed.input_revision, worker.input_revision);
            assert_eq!(resumed.latest_input_seq, worker.latest_input_seq);
            let result = resumed
                .conversation
                .iter()
                .find(|message| message.message_id == "wait-for-mac")
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&result.text).unwrap()["status"],
                "ready"
            );
            worker = resumed;
            wait_for_mac(&mut worker, "wait-for-removed-mac").await;

            assert_eq!(current.agent_request_device_generation("mac"), Some(1));
            let removed = update_roster(&db, &roster(1, vec!["linux".into()]))
                .await
                .unwrap();
            assert_eq!(removed.revision, 2);
            let replay = store.append_user_followup(&first).await.unwrap();
            assert!(!replay.newly_appended);
            assert_eq!(replay.input_revision, receipt.input_revision);
            let mut next = params(
                "managed-next-event",
                "managed-next-input",
                "Use both devices again",
            );
            next.device_id.clear();
            next.policy_revision = first.policy_revision;
            next.run_id.clone_from(&first.run_id);
            next.target_refs.clone_from(&first.target_refs);
            assert!(store.append_user_followup(&next).await.is_err());
            let restored = update_roster(&db, &roster(2, first.target_refs.clone()))
                .await
                .unwrap();
            assert_eq!(restored.revision, 3);
            drop(child_sessions);
            drop(workers);
            drop(sessions);
            drop(store);
            drop(db);
            let db = file_db(&path).await;
            let store = SignalAgentRunEventStore::new(db.clone());
            let workers_after_restart = crate::agent_subagent_store::SubAgentStore::new(db.clone());
            // A device removed from the conversation ends the wait.
            let crate::agent_subagent_store::MailboxClaimOutcome::Claimed(resumed) =
                workers_after_restart
                    .claim_mailbox_turn(&resume("personal-worker-after-removal"), false)
                    .await
                    .unwrap()
            else {
                panic!("a removed device ends the wait");
            };
            let result = resumed
                .session
                .conversation
                .iter()
                .find(|message| message.message_id == "wait-for-removed-mac")
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&result.text).unwrap()["status"],
                "unavailable"
            );
            assert_eq!(
                device_roster::current_request_devices(&db, &current)
                    .await
                    .unwrap(),
                vec!["linux"]
            );
            assert!(
                !device_roster::permits_current_target(&db, &current, "mac")
                    .await
                    .unwrap()
            );
            assert!(
                device_roster::permits_current_target(&db, &current, "linux")
                    .await
                    .unwrap()
            );
            assert_eq!(
                device_roster::current_request_devices(&db, &worker)
                    .await
                    .unwrap(),
                vec!["linux"]
            );
            assert!(
                !device_roster::permits_current_target(&db, &worker, "mac")
                    .await
                    .unwrap()
            );
            assert!(
                device_roster::permits_current_target(&db, &worker, "linux")
                    .await
                    .unwrap()
            );
            let next_receipt = store.append_user_followup(&next).await.unwrap();
            assert_eq!(next_receipt.input_revision, receipt.input_revision + 1);
            let row = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(&next.run_id))
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let fresh = input_context::decode_session(&row, InputSubject::from(&next)).unwrap();
            assert_eq!(fresh.agent_request_device_generation("mac"), Some(3));
            assert_eq!(fresh.agent_request_device_generation("linux"), Some(1));
            return;
        }

        use crate::entity::device_code;
        device_code::Entity::delete_many()
            .filter(device_code::Column::ClientId.eq("mac"))
            .exec(&db)
            .await
            .unwrap();
        let mut next = params("second-event", "second-input", "Check only Linux");
        next.device_id.clear();
        next.policy_revision = first.policy_revision;
        next.run_id.clone_from(&first.run_id);
        next.target_refs.clone_from(&first.target_refs);
        assert!(store.append_user_followup(&next).await.is_err());
        next.target_refs.remove(0);
        let next_receipt = store.append_user_followup(&next).await.unwrap();
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(&next.run_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let current = input_context::decode_session(&row, InputSubject::from(&next)).unwrap();
        assert_eq!(next_receipt.input_revision, receipt.input_revision + 1);
        assert!(!current.admits_agent_device("mac"));
        assert!(current.admits_agent_device("linux"));
        assert!(
            !store
                .append_user_followup(&first)
                .await
                .unwrap()
                .newly_appended
        );
        first.target_refs.remove(0);
        assert!(store.append_user_followup(&first).await.is_err());
    }

    #[tokio::test]
    async fn targetless_input_requires_its_personal_key_and_claim_revision() {
        personal_input_lifecycle(false).await;
    }

    #[tokio::test]
    async fn selectable_temporary_input_preserves_its_original_lifecycle() {
        personal_input_lifecycle(true).await;
    }

    async fn personal_input_lifecycle(temporary: bool) {
        use desk_diagnose_core::{
            conversation_key::{AgentConversationScope, derive_agent_conversation_key},
            seam::{ClaimTurnParams, SessionSeam},
            session::TriggerOrigin,
        };

        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalAgentRunEventStore::new(db.clone());
        let mut input = params("targetless-event", "targetless-input", "No device required");
        input.temporary_conversation = Some(temporary);
        input.device_id.clear();
        input.policy_revision = desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
        assert!(store.append_user_followup(&input).await.is_err());
        input.run_id = derive_agent_conversation_key(
            &input.actor_id,
            AgentConversationScope::Personal,
            input.client_conversation_id.as_deref().unwrap(),
        );
        input.read_context = Some(ReadContextSelection {
            external_issues: Vec::new(),
            external_issue_sources: Vec::new(),
            tool_names: vec![desk_agent_protocol::tool_names::WEB_FETCH_PAGE.into()],
            expires_at: None,
            terminal_outputs: Vec::new(),
            object_attachments: vec![],
            live_targets: vec![],
        });
        assert!(store.append_user_followup(&input).await.is_err());
        input.current_scope.granted = vec![desk_agent_protocol::Capability::WebFetchPage];
        let receipt = store.append_user_followup(&input).await.unwrap();
        assert!(receipt.newly_appended);
        assert!(
            !store
                .append_user_followup(&input)
                .await
                .unwrap()
                .newly_appended
        );

        let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .with_client_metadata(
                input.client_conversation_id.clone(),
                AgentSessionSurface::AiAgent,
            );
        let mut claim = ClaimTurnParams {
            conversation_id: input.run_id.clone(),
            actor_id: input.actor_id.clone(),
            device_id: String::new(),
            policy_revision: input.policy_revision,
            current_pdp_scope: input.current_scope.clone(),
            turn_id: "targetless-turn".into(),
            request_id: None,
            connection_id: None,
            trigger_origin: TriggerOrigin::User,
            now: input.created_at.clone(),
        };
        assert!(sessions.claim_turn(claim.clone()).await.is_err());
        let sessions = sessions.with_expected_input_revision(receipt.input_revision);
        // A scope with device authority is not a targetless scope.
        claim
            .current_pdp_scope
            .granted
            .push(desk_agent_protocol::Capability::CommandRunConfirmed);
        assert!(sessions.claim_turn(claim.clone()).await.is_err());
        claim.current_pdp_scope = input.current_scope.clone();
        let mut session = sessions.claim_turn(claim).await.unwrap();
        assert!(session.turn_state.is_active());
        assert!(session.has_admitted_targetless_input());
        assert_eq!(session.agent_data.as_ref().unwrap().temporary, temporary);
        input.temporary_conversation = Some(!temporary);
        assert!(store.append_user_followup(&input).await.is_err());
        input.temporary_conversation = Some(temporary);
        assert!(!session.admits_agent_device("device-1"));

        let snapshot = sessions
            .read_agent_snapshot_for_subject(&input.run_id, &input.actor_id, "")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.session.input_revision, receipt.input_revision);
        assert!(snapshot.capability_grants.is_empty());
        assert!(
            sessions
                .read_agent_snapshot_for_subject(&input.run_id, "another-actor", "")
                .await
                .unwrap()
                .is_none()
        );
        let listed = sessions
            .list_ai_agent_sessions(&input.actor_id, "", 10)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].session_id, input.run_id);
        assert!(
            sessions
                .list_ai_agent_sessions("another-actor", "", 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            sessions
                .list_ai_agent_sessions(&input.actor_id, "device-1", 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            sessions
                .delete_for_subject(&input.run_id, "another-actor", "")
                .await
                .is_err()
        );
        sessions
            .delete_for_subject(&input.run_id, &input.actor_id, "")
            .await
            .unwrap();
        assert_eq!(
            sessions
                .delete_for_subject(&input.run_id, &input.actor_id, "")
                .await
                .unwrap(),
            None
        );
        assert!(
            sessions
                .list_ai_agent_sessions(&input.actor_id, "", 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(sessions.save(&mut session).await.is_err());
        assert!(store.append_user_followup(&input).await.is_err());
        let marker = crate::entity::agent_file_recovery_cleanup::Entity::find_by_id(&input.run_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(marker.history_deleted_at_unix_ms.is_some());
        assert!(marker.completed_at_unix_ms.is_some());
    }

    #[actix_web::test]
    async fn targetless_web_owner_decision_issues_only_the_frozen_web_grant() {
        check_targetless_web_permission(false).await;
    }

    #[actix_web::test]
    async fn targetless_stop_fences_web_permission_and_allows_new_input() {
        check_targetless_web_permission(true).await;
    }

    async fn check_targetless_web_permission(stop_before_resume: bool) {
        use crate::remote_tool_edge::{SignalAiAgentTools, SignalRemoteToolPendingStore};
        use desk_agent_protocol::ai_agent::subagent::AiAgentStopControl;
        use desk_agent_protocol::capability_provider::ProductSurface;
        use desk_diagnose_core::{
            capability_availability::CapabilityAvailability,
            chat::ToolCall,
            conversation_key::{AgentConversationScope, derive_agent_conversation_key},
            dynamic_run::{
                PermissionDecisionItem, PermissionItemDecision, PermissionRequestState,
                PermissionRequestedEvent,
            },
            permission_grant::PermissionGrantIssuanceContext,
            permission_tools::{REQUEST_CAPABILITY_GRANTS_TOOL_NAME, build_permission_request},
            seam::{ClaimTurnParams, SessionSeam, ToolSeam},
            session::{TriggerOrigin, TurnState},
        };
        use desk_signal_facade::model::connection::SharedConnectionMap;
        use std::sync::Arc;

        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalAgentRunEventStore::new(db.clone());
        let now = desk_agent_data_store::datetime::utc_now();
        let mut input = params("web-input-event", "web-input", "Read public documentation");
        input.device_id.clear();
        input.policy_revision = desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
        input.run_id = derive_agent_conversation_key(
            &input.actor_id,
            AgentConversationScope::Personal,
            input.client_conversation_id.as_deref().unwrap(),
        );
        input.created_at = now.to_rfc3339();
        let tool = desk_agent_protocol::tool_names::WEB_FETCH_PAGE;
        let search = desk_agent_protocol::tool_names::WEB_SEARCH;
        input.current_scope.granted = vec![
            desk_agent_protocol::Capability::WebFetchPage,
            desk_agent_protocol::Capability::WebSearch,
        ];
        input.read_context = Some(ReadContextSelection {
            external_issues: Vec::new(),
            external_issue_sources: Vec::new(),
            tool_names: vec![tool.into(), search.into()],
            expires_at: None,
            terminal_outputs: Vec::new(),
            object_attachments: vec![],
            live_targets: vec![],
        });
        let receipt = store.append_user_followup(&input).await.unwrap();
        let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .with_client_metadata(
                input.client_conversation_id.clone(),
                AgentSessionSurface::AiAgent,
            )
            .with_expected_input_revision(receipt.input_revision);
        let mut session = sessions
            .claim_turn(ClaimTurnParams {
                conversation_id: input.run_id.clone(),
                actor_id: input.actor_id.clone(),
                device_id: String::new(),
                policy_revision: input.policy_revision,
                current_pdp_scope: input.current_scope.clone(),
                turn_id: "targetless-web-turn".into(),
                request_id: None,
                connection_id: None,
                trigger_origin: TriggerOrigin::User,
                now: now.to_rfc3339(),
            })
            .await
            .unwrap();
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry_ref();
        let tools = SignalAiAgentTools::new(
            db.clone(),
            registry.clone().with_web_search_binding(
                crate::web_search_config::read(&db).await.unwrap().binding(),
            ),
            Arc::new(SharedConnectionMap::default()),
            Arc::new(SignalRemoteToolPendingStore::default()),
            String::new(),
            String::new(),
            input.actor_id.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            input.run_id.clone(),
            session.current_turn_id.clone().unwrap(),
            input.policy_revision,
            1,
            vec![],
            30_000,
        );
        let destination = input
            .message
            .data_envelope
            .as_ref()
            .unwrap()
            .allowed_destinations[0]
            .clone();
        tools
            .bind_original_input(
                receipt.input_revision,
                input.read_context.clone().unwrap(),
                destination,
                input.client_conversation_id.clone(),
            )
            .unwrap();
        let fetch = ToolCall {
            id: "fetch".into(),
            name: tool.into(),
            arguments_json: r#"{"url":"https://example.com/docs"}"#.into(),
        };
        // Without a grant the read is not dispatched; the loop proposes it instead.
        let denied = tools.read_outcome(&fetch).await.unwrap();
        assert!(
            matches!(
                denied,
                desk_diagnose_core::seam::ReadOutcome::GrantRequired {
                    input_mismatch: false
                }
            ),
            "{denied:?}"
        );
        // A follow-up may omit the keywords. A newly composed query still
        // needs its own export grant before contacting the search provider.
        let query = ToolCall {
            id: "search".into(),
            name: search.into(),
            arguments_json: serde_json::json!({"query":"Rust language documentation"}).to_string(),
        };
        assert!(matches!(
            tools.read_outcome(&query).await.unwrap(),
            desk_diagnose_core::seam::ReadOutcome::GrantRequired {
                input_mismatch: false
            }
        ));
        let forged = ToolCall {
            id: "edge".into(),
            name: "browser_snapshot_page".into(),
            arguments_json: "{}".into(),
        };
        assert_eq!(
            tools.run_read(&forged).await.unwrap_err().kind,
            desk_agent_protocol::AgentErrorKind::InvalidInput
        );
        // Even at the resolved entry point a targetless turn has no browser surface.
        let ctx = desk_diagnose_core::seam::ExecContext {
            agent_turn_fence: None,
            conversation_id: session.conversation_id.clone(),
            turn_id: session.current_turn_id.clone().unwrap(),
            tool_call_id: forged.id.clone(),
            actor_id: session.actor_id.clone(),
            policy_revision: session.policy_revision,
            scope: session.scope_snapshot.clone(),
            connection_id: None,
        };
        let resolved = desk_diagnose_core::resolved_call::ResolvedCall::fixture(&forged);
        let completion = tools.run_read_versioned(&resolved, &ctx, None).await;
        assert_eq!(
            completion.outcome.unwrap_err().kind,
            desk_agent_protocol::AgentErrorKind::PermissionDenied
        );
        let request = build_permission_request(&ToolCall {
            id: "web-plan".into(),
            name: REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
            arguments_json: serde_json::json!({"items":[{"item_id":"web", "tool_name":tool, "exact_input":{"url":"https://example.com/docs"}, "reason":"Read public documentation"}]}).to_string(),
        }, registry, "web-permission".into(), session.input_revision, now.to_rfc3339()).unwrap();
        session.add_permission_request(request.clone()).unwrap();
        session.last_event_seq += 1;
        let event = PermissionRequestedEvent {
            approval_mode_revision: None,
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "web-permission-event".into(),
                run_id: input.run_id.clone(),
                event_seq: session.last_event_seq,
                input_revision: session.input_revision,
                kind: AgentRunEventKind::PermissionRequested,
                correlation_id: Some(request.request_id.clone()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: now.to_rfc3339(),
            },
            request,
        };
        sessions
            .save_permission_request(&mut session, &event)
            .await
            .unwrap();
        if stop_before_resume {
            let mut unapproved = event.clone();
            unapproved.request.request_id = "unapproved-web-permission".into();
            unapproved.event.event_id = "unapproved-web-permission-event".into();
            unapproved.event.correlation_id = Some(unapproved.request.request_id.clone());
            session.last_event_seq += 1;
            unapproved.event.event_seq = session.last_event_seq;
            session
                .add_permission_request(unapproved.request.clone())
                .unwrap();
            sessions
                .save_permission_request(&mut session, &unapproved)
                .await
                .unwrap();
        }
        session
            .conversation
            .iter_mut()
            .find(|message| message.message_id == input.message.message_id)
            .unwrap()
            .turn_id = session.current_turn_id.clone();
        session.finish_turn(TurnState::Idle, now.to_rfc3339());
        sessions.save(&mut session).await.unwrap();
        if !stop_before_resume {
            // AI review covers the same central web request the owner may approve.
            use crate::agent_approval_store as approvals;
            use crate::config::ConfigConnection;
            let ms = now.timestamp_millis() as u64;
            db.config_context()
                .update::<_, sea_orm::DbErr, _>(|file| {
                    file.approval_gateway.gateway.base_url = Some("http://127.0.0.1:1".into());
                    file.approval_gateway.gateway.model = Some("reviewer".into());
                    file.approval_gateway.gateway.api_key = Some("test-key".into());
                    file.approval_gateway.gateway.wire_protocol = Some(
                        desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
                    );
                    Ok(Some(()))
                })
                .await
                .unwrap();
            for _ in 0..2 {
                approvals::discover_default_review_roots(&db, 0, 64, ms)
                    .await
                    .unwrap();
            }
            assert!(
                approvals::load_latest_for_subject(&db, &input.run_id, &input.actor_id, "")
                    .await
                    .unwrap()
                    .is_some()
            );
            let pending = approvals::pending_permission_reviews(&db, 0, 64, ms)
                .await
                .unwrap()
                .0;
            let selected = pending
                .iter()
                .find(|row| row.request_id == event.request.request_id)
                .unwrap();
            assert!(selected.device_id.is_empty() && selected.target_device_id.is_empty());
            let search = crate::web_search_config::read(&db).await.unwrap();
            let review_registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry()
                .with_web_search_binding(search.binding());
            let candidates = approvals::prepare_permission_review_batch(
                &db,
                &input.run_id,
                &input.actor_id,
                "",
                &event.request.request_id,
                desk_diagnose_core::approval_review::PendingRequestKind::Permission,
                &review_registry,
                ProductSurface::OssPersonalOwner,
                desk_diagnose_core::web_research::CENTRAL_WEB_READINESS_REVISION,
                ms,
            )
            .await
            .unwrap();
            assert_eq!(candidates.len(), 1);
            assert!(candidates[0].device_id.is_empty());
            db.config_context()
                .update::<_, sea_orm::DbErr, _>(|file| {
                    file.approval_gateway.enabled = false;
                    Ok(Some(()))
                })
                .await
                .unwrap();
        }
        let queued = if stop_before_resume {
            None
        } else {
            let next = AppendUserFollowupParams {
                event_id: "queued-personal-web".into(),
                message: params("new-event", "queued-personal-web", "Check the next item").message,
                ..input.clone()
            };
            let ask = desk_agent_protocol::ai_agent::AiAgentAsk {
                question: next.message.text.clone(),
                client_message_id: next.message.message_id.clone(),
                client_timezone: next.client_timezone.clone(),
                conversation_id: next.client_conversation_id.clone(),
                ..Default::default()
            };
            let OwnerAdmissionResult::Queued {
                row: queued,
                waiting,
            } = store
                .admit_user_input(
                    &next,
                    None,
                    OwnerAdmission::Enqueue {
                        ask: &ask,
                        limit: 4,
                        reply_connection_id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected a durable queued request")
            };
            assert_eq!(waiting, Some(true), "a pending permission holds the slot");
            assert!(matches!(
                store
                    .admit_user_input(
                        &next,
                        None,
                        OwnerAdmission::Activate {
                            issue_source: None,
                            request_id: &queued.request_id
                        }
                    )
                    .await
                    .unwrap(),
                OwnerAdmissionResult::Waiting
            ));
            Some((next, queued.request_id.clone()))
        };
        let item = &event.request.items[0];
        let inventory = [CapabilityAvailability {
            provider_id: item.provider_id.clone(),
            capability_id: registry
                .capability_for_tool(tool)
                .unwrap()
                .wire
                .capability_id
                .clone(),
            tool_name: tool.into(),
            compiled: true,
            enabled: true,
            connected: true,
            ready: true,
            reason: None,
        }];
        let decide = |actor, request_id| {
            sessions.decide_permission_request(
                &input.run_id,
                actor,
                "",
                request_id,
                vec![PermissionDecisionItem {
                    item_id: item.item_id.clone(),
                    decision: PermissionItemDecision::Approve {
                        resource_scope: item.resource_scope.clone(),
                        operation_scope: item.operation_scope.clone(),
                        export_destinations: vec![],
                        max_uses: 1,
                    },
                }],
                PermissionGrantIssuanceContext {
                    surface: ProductSurface::OssPersonalOwner,
                    registry,
                    inventory: &inventory,
                    readiness_revision: 1,
                    now_unix_ms: now.timestamp_millis() as u64,
                    implicit_fresh_object_refs: &[],
                },
                &input.created_at,
            )
        };
        let request_id = &event.request.request_id;
        assert!(decide("another-owner", request_id).await.is_err());
        let first = decide(&input.actor_id, request_id).await.unwrap();
        assert!(first.newly_recorded);
        assert_eq!(first.state, PermissionRequestState::Approved);
        assert!(
            !decide(&input.actor_id, request_id)
                .await
                .unwrap()
                .newly_recorded
        );
        let snapshot = sessions
            .read_agent_snapshot_for_subject(&input.run_id, &input.actor_id, "")
            .await
            .unwrap()
            .unwrap();
        let [grant] = snapshot.capability_grants.as_slice() else {
            panic!("expected a single web grant")
        };
        assert_eq!(grant.tool_name, tool);
        assert!(grant.target_device_id.is_empty());
        assert_eq!(
            grant.issued_by,
            desk_agent_protocol::capability_grant::CapabilityGrantIssuer::UserDecision
        );
        assert!(
            tools
                .run_read(&fetch)
                .await
                .unwrap_err()
                .message
                .contains("lease is unavailable")
        );
        let candidates = sessions.permission_resume_candidates(0, 1).await.unwrap();
        let [candidate] = candidates.as_slice() else {
            panic!("expected a single pending decision")
        };
        let pending = sessions
            .pending_permission_resume(candidate, now)
            .await
            .unwrap()
            .unwrap();
        if let Some((next, request_id)) = &queued {
            assert!(matches!(
                store
                    .admit_user_input(
                        next,
                        None,
                        OwnerAdmission::Activate {
                            request_id,
                            issue_source: None
                        }
                    )
                    .await
                    .unwrap(),
                OwnerAdmissionResult::Waiting
            ));
        }
        let mut claim = ClaimTurnParams {
            conversation_id: input.run_id.clone(),
            actor_id: input.actor_id.clone(),
            device_id: String::new(),
            policy_revision: input.policy_revision,
            current_pdp_scope: input.current_scope.clone(),
            turn_id: crate::agent_session_store::permission_resume::turn_id(
                &input.run_id,
                &event.request.request_id,
            ),
            request_id: None,
            connection_id: None,
            trigger_origin: TriggerOrigin::PermissionDecision,
            now: now.to_rfc3339(),
        };
        assert!(sessions.claim_turn(claim.clone()).await.is_err());
        let resume = sessions.clone().with_permission_resume(
            request_id.clone(),
            pending.version,
            snapshot.capability_grants,
        );
        if stop_before_resume {
            let stops = crate::agent_subagent_store::SubAgentStore::new(db);
            let control = AiAgentStopControl {
                client_request_id: "stop-personal-web".into(),
                expected_input_revision: pending.input_revision,
                expected_control_revision: pending.control_revision,
                subagent_choice: None,
            };
            assert!(
                stops
                    .stop_for_owner(&input.run_id, "another-owner", "", &control)
                    .await
                    .is_err()
            );
            let stopped = stops
                .stop_for_owner(&input.run_id, &input.actor_id, "", &control)
                .await
                .unwrap();
            assert_eq!(
                stopped,
                stops
                    .stop_for_owner(&input.run_id, &input.actor_id, "", &control)
                    .await
                    .unwrap()
            );
            assert_eq!(
                stopped.result.control_revision,
                control.expected_control_revision + 1
            );
            assert!(resume.claim_turn(claim.clone()).await.is_err());
            assert!(
                sessions
                    .pending_permission_resume(
                        candidate,
                        desk_agent_data_store::datetime::utc_now()
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                sessions
                    .permission_resume_candidates(0, 1)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let snapshot = sessions
                .read_agent_snapshot_for_subject(&input.run_id, &input.actor_id, "")
                .await
                .unwrap()
                .unwrap();
            assert!(snapshot.session.main_stopped);
            assert_eq!(
                snapshot.session.permission_requests[1].state,
                PermissionRequestState::Withdrawn
            );
            assert_eq!(snapshot.capability_grants.len(), 1);
            assert!(
                decide(&input.actor_id, "unapproved-web-permission")
                    .await
                    .is_err()
            );
            assert!(
                !decide(&input.actor_id, request_id)
                    .await
                    .unwrap()
                    .newly_recorded
            );
            let next = AppendUserFollowupParams {
                event_id: "after-personal-stop".into(),
                message: params("new-event", "after-stop", "A new personal request").message,
                created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                ..input.clone()
            };
            let receipt = store.append_user_followup(&next).await.unwrap();
            claim.trigger_origin = TriggerOrigin::User;
            claim.turn_id = "after-stop-turn".into();
            claim.request_id = Some("after-stop-request".into());
            claim.now = next.created_at;
            let mut claimed = sessions
                .clone()
                .with_expected_input_revision(receipt.input_revision)
                .claim_turn(claim)
                .await
                .unwrap();
            assert!(!claimed.main_stopped);
            // The owner's new input clears the stop mark.
            assert!(claimed.stopped_at.is_none());
            assert_eq!(claimed.input_revision, pending.input_revision + 1);
            assert_eq!(claimed.control_revision, stopped.result.control_revision);
            let active_control = AiAgentStopControl {
                client_request_id: "stop-active-personal-web".into(),
                expected_input_revision: claimed.input_revision,
                expected_control_revision: claimed.control_revision,
                subagent_choice: None,
            };
            let stopped = stops
                .stop_for_owner(&input.run_id, &input.actor_id, "", &active_control)
                .await
                .unwrap();
            assert_eq!(stopped.cancel_request_ids, ["after-stop-request"]);
            claimed.finish_turn(
                TurnState::Idle,
                desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            );
            assert!(sessions.save(&mut claimed).await.is_err());
            return;
        }
        let mut resumed = resume.claim_turn(claim.clone()).await.unwrap();
        assert_eq!(resumed.input_revision, session.input_revision);
        assert_eq!(resumed.chain_id, session.chain_id);
        assert!(resume.claim_turn(claim.clone()).await.is_err());
        resumed.finish_turn(TurnState::Idle, now.to_rfc3339());
        resume.save(&mut resumed).await.unwrap();
        assert!(
            resume
                .pending_permission_resume(candidate, now)
                .await
                .unwrap()
                .is_none()
        );
        let (next, request_id) = queued.unwrap();
        let next_receipt = store
            .admit_user_input(
                &next,
                None,
                OwnerAdmission::Activate {
                    issue_source: None,
                    request_id: &request_id,
                },
            )
            .await
            .unwrap()
            .native()
            .unwrap();
        assert_eq!(next_receipt.input_revision, resumed.input_revision + 1);
        let saved = main_request::load(&db, &next.actor_id, &next.run_id, &request_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.input_revision,
            Some(next_receipt.input_revision as i64)
        );
        assert!(saved.pending_input_json.is_some());
        let queued_sessions = sessions
            .with_expected_input_revision(next_receipt.input_revision)
            .with_queued_input(request_id.clone(), next.message.message_id.clone());
        claim.trigger_origin = TriggerOrigin::User;
        claim.turn_id = "queued-owner-turn".into();
        let next_claim = queued_sessions.claim_turn(claim).await.unwrap();
        assert_eq!(next_claim.input_revision, next_receipt.input_revision);
        assert!(
            main_request::load(&db, &next.actor_id, &next.run_id, &request_id)
                .await
                .unwrap()
                .unwrap()
                .pending_input_json
                .is_none()
        );
    }

    #[tokio::test]
    async fn main_request_queue_recovers_activated_input_after_file_reopen() {
        verify_main_request_recovery(false).await;
    }

    #[tokio::test]
    async fn main_request_queue_stop_and_resume_preserve_the_unclaimed_activation() {
        verify_main_request_recovery(true).await;
    }

    #[tokio::test]
    async fn workbench_activation_preserves_the_previous_work_session() {
        verify_workbench_stop(false).await;
    }

    /// The earlier work's turn ended while its ordinary command and a service
    /// still run: the workbench stop cancels the command, keeps the service
    /// and records the stop on that work.
    #[tokio::test]
    async fn a_workbench_stop_cancels_an_idle_work_session_s_running_command() {
        verify_workbench_stop(true).await;
    }

    /// An ordinary command and a service of `session` still running.
    async fn seed_running_works(
        db: &DatabaseConnection,
        session: &mut PersistedAgentSession,
    ) -> (
        crate::entity::agent_exec_task::Model,
        crate::entity::agent_exec_task::Model,
    ) {
        use crate::agent_subagent_store::seed_native_stop_test;
        use desk_diagnose_core::session::{ActionIdentity, ExecutionState};
        use sea_orm::ActiveModelTrait;
        let conversation = session.conversation_id.clone();
        let command = seed_native_stop_test(db, &conversation, "work-a-command").await;
        let mut service: crate::entity::agent_exec_task::ActiveModel =
            seed_native_stop_test(db, &conversation, "work-a-service")
                .await
                .into();
        service.run_mode = Set(crate::agent_exec_store::RUN_MODE_BACKGROUND.into());
        let service = service.update(db).await.unwrap();
        for (row, run_mode) in [
            (&command, desk_agent_protocol::exec::ExecRunMode::Foreground),
            (&service, desk_agent_protocol::exec::ExecRunMode::Background),
        ] {
            session.execution_state.insert(ExecutionState::Executing {
                action: ActionIdentity::agent_exec(
                    row.id,
                    &row.exec_request_id,
                    &row.execution_generation,
                ),
                run_mode,
            });
        }
        (command, service)
    }

    async fn verify_workbench_stop(running_a: bool) {
        use crate::entity::agent_delegation_group as group;
        use desk_diagnose_core::{native_ids::workbench_work_conversation, session::TurnState};
        use desk_diagnose_core::{
            seam::{ClaimTurnParams, SessionSeam},
            session::TriggerOrigin,
        };

        let directory = tempfile::tempdir().unwrap();
        let db = file_db(&directory.path().join("workbench.sqlite")).await;
        let store = SignalAgentRunEventStore::new(db.clone());
        let now = desk_agent_data_store::datetime::utc_now();
        let mut a = params("event-a", "work-a", "Check work A");
        let mut b = params("event-b", "work-b", "Check work B");
        let workbench_key = desk_diagnose_core::conversation_key::derive_agent_conversation_key(
            &a.actor_id,
            desk_diagnose_core::conversation_key::AgentConversationScope::Personal,
            a.client_conversation_id.as_deref().unwrap(),
        );
        let workbench_id = workbench_key.as_str();
        for input in [&mut a, &mut b] {
            input.device_id.clear();
            input.run_id = workbench_id.into();
            input.policy_revision =
                desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
            input.created_at = now.to_rfc3339();
            input.read_context =
                Some(ReadContextSelection::capture(&[], &input.current_scope).unwrap());
        }
        let mut root = PersistedAgentSession::new_workbench_coordinator(
            &a.actor_id,
            workbench_id,
            None,
            a.policy_revision,
            a.current_scope.clone(),
            &a.created_at,
        )
        .unwrap();
        root.adopt_client_metadata(
            a.client_conversation_id.as_deref(),
            AgentSessionSurface::AiAgent,
        );
        let root_row = agent_session::ActiveModel {
            conversation_id: Set(root.conversation_id.clone()),
            actor_id: Set(root.actor_id.clone()),
            device_id: Set(String::new()),

            state_json: Set(root.encode_json_for_storage().unwrap()),
            version: Set(root.version),
            lease_token: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let mut request_ids = Vec::new();
        for input in [&mut a, &mut b] {
            let ask = desk_agent_protocol::ai_agent::AiAgentAsk {
                question: input.message.text.clone(),
                client_message_id: input.message.message_id.clone(),
                client_timezone: input.client_timezone.clone(),
                conversation_id: input.client_conversation_id.clone(),
                ..Default::default()
            };
            let OwnerAdmissionResult::Queued { row, .. } = store
                .admit_user_input(
                    input,
                    None,
                    OwnerAdmission::Enqueue {
                        ask: &ask,
                        limit: 4,
                        reply_connection_id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected queued work");
            };
            input.run_id =
                workbench_work_conversation(&input.actor_id, workbench_id, &row.request_id);
            request_ids.push(row.request_id);
        }
        let activation_a = OwnerAdmission::Activate {
            issue_source: None,
            request_id: &request_ids[0],
        };
        let activation_b = OwnerAdmission::Activate {
            issue_source: None,
            request_id: &request_ids[1],
        };
        assert!(
            store
                .admit_user_input(&b, None, activation_a)
                .await
                .is_err()
        );
        assert!(matches!(
            store
                .admit_user_input(&b, None, activation_b)
                .await
                .unwrap(),
            OwnerAdmissionResult::Waiting
        ));
        let mut root_input = a.clone();
        root_input.run_id = workbench_id.into();
        assert!(
            store
                .admit_user_input(&root_input, None, OwnerAdmission::Native)
                .await
                .is_err()
        );

        let mut saved_a = None;
        let mut running_a_works = None;
        for (input, activation, request_id) in [
            (&a, activation_a, &request_ids[0]),
            (&b, activation_b, &request_ids[1]),
        ] {
            let receipt = store
                .admit_user_input(input, None, activation)
                .await
                .unwrap()
                .native()
                .unwrap();
            assert_eq!(receipt.input_revision, 1);
            assert_eq!(receipt.main_request_id.as_ref(), Some(request_id));
            let replay = store
                .admit_user_input(input, None, activation)
                .await
                .unwrap()
                .native()
                .unwrap();
            assert!(!replay.newly_appended);
            let claim = ClaimTurnParams {
                conversation_id: input.run_id.clone(),
                actor_id: input.actor_id.clone(),
                device_id: input.device_id.clone(),
                turn_id: format!("turn-{request_id}"),
                request_id: Some(request_id.clone()),
                connection_id: None,
                policy_revision: input.policy_revision,
                current_pdp_scope: input.current_scope.clone(),
                now: input.created_at.clone(),
                trigger_origin: TriggerOrigin::User,
            };
            let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
                .with_client_metadata(
                    input.client_conversation_id.clone(),
                    AgentSessionSurface::AiAgent,
                )
                .with_expected_input_revision(1)
                .with_queued_input(request_id.clone(), input.message.message_id.clone());
            let mut session = sessions.claim_turn(claim).await.unwrap();
            assert_eq!(session.agent_role.workbench_id(), Some(workbench_id));
            assert_eq!(
                session.agent_role.workbench_request_id(),
                Some(request_id.as_str())
            );
            let persisted = group::Entity::find()
                .filter(group::Column::RootConversationId.eq(&input.run_id))
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let source = crate::agent_subagent_store::decode_creation(&persisted).unwrap();
            assert_eq!(source.source.workbench_id(), Some(workbench_id));
            assert_eq!(source.main_request_id.as_ref(), Some(request_id));
            assert_eq!(source.owner_requirement, input.message);
            assert!(
                main_request::load(&db, &input.actor_id, workbench_id, request_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .pending_input_json
                    .is_none()
            );
            if input.run_id == a.run_id {
                assert!(matches!(
                    store
                        .admit_user_input(&b, None, activation_b)
                        .await
                        .unwrap(),
                    OwnerAdmissionResult::Waiting
                ));
                session.automation_turns_used = 3;
                session.review_request_turn_id = "approval-a".into();
                session.finish_turn(TurnState::Idle, input.created_at.clone());
                if running_a {
                    running_a_works = Some(seed_running_works(&db, &mut session).await);
                }
                sessions.save(&mut session).await.unwrap();
                saved_a = agent_session::Entity::find()
                    .filter(agent_session::Column::ConversationId.eq(&input.run_id))
                    .one(&db)
                    .await
                    .unwrap();
            }
        }
        assert_eq!(
            agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(&a.run_id))
                .one(&db)
                .await
                .unwrap(),
            saved_a
        );
        let root_after = agent_session::Entity::find_by_id(root_row.id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let root_after = PersistedAgentSession::decode_json(&root_after.state_json).unwrap();
        assert_eq!(
            root_after.coordinating_work.as_deref(),
            Some(request_ids[1].as_str())
        );
        assert_eq!(root_after.control_revision, root.control_revision);
        assert_eq!(root_after.input_revision, root.input_revision);
        assert_eq!(root_after.conversation, root.conversation);
        let stop = crate::agent_subagent_store::SubAgentStore::new(db.clone());
        let control = desk_agent_protocol::ai_agent::subagent::AiAgentStopControl {
            client_request_id: "stop-active-workbench-work".into(),
            expected_input_revision: 0,
            expected_control_revision: root_after.control_revision,
            subagent_choice: None,
        };
        let stopped = stop
            .stop_for_owner(workbench_id, &root_after.actor_id, "", &control)
            .await
            .unwrap();
        assert_eq!(stopped.result.input_revision, 0);
        assert!(stopped.cancel_request_ids.contains(&request_ids[1]));
        let work = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(&b.run_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let work = PersistedAgentSession::decode_json(&work.state_json).unwrap();
        assert!(work.main_stopped);
        assert_eq!(work.turn_state, TurnState::Cancelled);
        let work_a = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(&a.run_id))
            .one(&db)
            .await
            .unwrap();
        if let Some((command, service)) = running_a_works {
            let work_a = PersistedAgentSession::decode_json(&work_a.unwrap().state_json).unwrap();
            assert!(work_a.main_stopped);
            assert!(work_a.stopped_at.is_some());
            let current = |id: i64| {
                let db = db.clone();
                async move {
                    crate::entity::agent_exec_task::Entity::find_by_id(id)
                        .one(&db)
                        .await
                        .unwrap()
                        .unwrap()
                }
            };
            crate::agent_subagent_store::assert_stop_only(&command, &current(command.id).await);
            assert_eq!(current(service.id).await, service);
        } else {
            assert_eq!(stopped.cancel_request_ids, vec![request_ids[1].clone()]);
            assert_eq!(work_a, saved_a);
        }
        let group = group::Entity::find()
            .filter(group::Column::RootConversationId.eq(&a.run_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(!group.parent_active);
        let revision = stop
            .resume_main_queue_for_owner(
                workbench_id,
                &root_after.actor_id,
                "",
                stopped.result.control_revision,
            )
            .await
            .unwrap();
        let root_row = agent_session::Entity::find_by_id(root_row.id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let resumed = PersistedAgentSession::decode_json(&root_row.state_json).unwrap();
        assert_eq!(resumed.control_revision, revision);
        assert!(!resumed.main_stopped);
        // A queue resume keeps the stop mark.
        assert!(resumed.stopped_at.is_some());
        assert!(resumed.coordinating_work.is_none());
    }

    async fn verify_main_request_recovery(stopped: bool) {
        use desk_diagnose_core::{
            seam::{ClaimTurnParams, SessionSeam},
            session::TriggerOrigin,
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("main-requests.sqlite");
        let db = file_db(&path).await;
        let events = SignalAgentRunEventStore::new(db.clone());
        let mut next = params("queued-event", "queued-input", "Analyze next");
        next.device_id.clear();
        next.policy_revision = desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
        next.run_id = desk_diagnose_core::conversation_key::derive_agent_conversation_key(
            &next.actor_id,
            desk_diagnose_core::conversation_key::AgentConversationScope::Personal,
            next.client_conversation_id.as_deref().unwrap(),
        );
        next.read_context = Some(ReadContextSelection::capture(&[], &next.current_scope).unwrap());
        let ask = desk_agent_protocol::ai_agent::AiAgentAsk {
            question: next.message.text.clone(),
            client_message_id: next.message.message_id.clone(),
            client_timezone: next.client_timezone.clone(),
            conversation_id: next.client_conversation_id.clone(),
            ..Default::default()
        };
        let enqueue = || OwnerAdmission::Enqueue {
            ask: &ask,
            limit: 4,
            reply_connection_id: None,
        };
        let OwnerAdmissionResult::Queued { row, waiting } = events
            .admit_user_input(&next, None, enqueue())
            .await
            .unwrap()
        else {
            panic!("expected queued input")
        };
        assert_eq!(
            waiting,
            Some(false),
            "an idle conversation activates at once"
        );
        let OwnerAdmissionResult::Queued {
            row: replayed,
            waiting: replay_waiting,
        } = events
            .admit_user_input(&next, None, enqueue())
            .await
            .unwrap()
        else {
            panic!("expected the queued replay")
        };
        assert_eq!(replayed.request_id, row.request_id);
        assert_eq!(replay_waiting, None, "a replay is not judged again");
        let receipt = |db: DatabaseConnection, request: Option<String>| {
            let actor = next.actor_id.clone();
            let run = next.run_id.clone();
            async move {
                main_request::receipts(&db, &actor, &run, request.as_deref())
                    .await
                    .unwrap()
            }
        };
        let queued = receipt(db.clone(), None).await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].question.as_deref(), Some("Analyze next"));
        let activation = OwnerAdmission::Activate {
            issue_source: None,
            request_id: &row.request_id,
        };
        let admitted = events
            .admit_user_input(&next, None, activation)
            .await
            .unwrap()
            .native()
            .unwrap();
        let activated = receipt(db.clone(), None).await;
        assert_eq!(
            activated[0].state,
            desk_agent_protocol::ai_agent::MainRequestState::Activated
        );
        assert_eq!(
            activated[0].question.as_deref(),
            Some("Analyze next"),
            "an activated input keeps its text until the session commits it"
        );
        drop(events);
        drop(db);

        let db = file_db(&path).await;
        let heads = main_request::recovery_heads(&db, 0, 4).await.unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].request_id, row.request_id);
        assert_eq!(FrozenRequestInput::decode(&heads[0]).unwrap().ask, ask);
        use crate::entity::agent_delegation_group as group;
        let persisted = group::Entity::find().one(&db).await.unwrap().unwrap();
        let source = crate::agent_subagent_store::decode_creation(&persisted).unwrap();
        assert_eq!(
            source.main_request_id.as_deref(),
            Some(row.request_id.as_str())
        );
        assert_eq!(source.root_conversation_id, next.run_id);
        assert_eq!(source.parent_input_revision, admitted.input_revision);
        assert_eq!(source.owner_requirement, next.message);
        let events = SignalAgentRunEventStore::new(db.clone());
        let replay = events
            .admit_user_input(&next, None, activation)
            .await
            .unwrap()
            .native()
            .unwrap();
        assert!(!replay.newly_appended);
        assert_eq!(replay.input_revision, admitted.input_revision);
        let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .with_client_metadata(next.client_conversation_id.clone(), next.surface)
            .with_expected_input_revision(replay.input_revision)
            .with_queued_input(
                replay.main_request_id.unwrap(),
                next.message.message_id.clone(),
            );
        let claim = ClaimTurnParams {
            conversation_id: next.run_id.clone(),
            actor_id: next.actor_id.clone(),
            device_id: next.device_id.clone(),
            policy_revision: next.policy_revision,
            current_pdp_scope: next.current_scope.clone(),
            turn_id: "first-queued-turn".into(),
            request_id: None,
            connection_id: None,
            trigger_origin: TriggerOrigin::User,
            now: next.created_at.clone(),
        };
        if stopped {
            let controls = crate::agent_subagent_store::SubAgentStore::new(db.clone());
            let stop = controls
                .stop_for_owner(
                    &next.run_id,
                    &next.actor_id,
                    "",
                    &desk_agent_protocol::ai_agent::subagent::AiAgentStopControl {
                        client_request_id: "pause-queued-input".into(),
                        expected_input_revision: admitted.input_revision,
                        expected_control_revision: 1,
                        subagent_choice: None,
                    },
                )
                .await
                .unwrap();
            assert!(matches!(
                sessions.claim_turn(claim.clone()).await,
                Err(desk_diagnose_core::seam::ClaimError::Busy)
            ));
            let heads = main_request::recovery_heads(&db, 0, 4).await.unwrap();
            assert_eq!(heads.len(), 1);
            assert_eq!(heads[0].request_id, row.request_id);
            assert!(
                controls
                    .resume_main_queue_for_owner(&next.run_id, &next.actor_id, "", 1)
                    .await
                    .is_err()
            );
            let stopped_revision = stop.result.control_revision;
            let resumed = controls
                .resume_main_queue_for_owner(&next.run_id, &next.actor_id, "", stopped_revision)
                .await
                .unwrap();
            assert_eq!(resumed, stopped_revision + 1);
            assert_eq!(
                controls
                    .resume_main_queue_for_owner(&next.run_id, &next.actor_id, "", stopped_revision)
                    .await
                    .unwrap(),
                resumed
            );
        }
        let owner = sessions.claim_turn(claim.clone()).await.unwrap();
        assert_eq!(owner.input_revision, admitted.input_revision);
        if stopped {
            assert_ne!(
                owner.delegation_group_id.as_deref(),
                Some(persisted.group_id.as_str())
            );
            let old = group::Entity::find_by_id(persisted.id)
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            assert!(!old.parent_active);
        }
        use desk_diagnose_core::subagent::reservation::{CallAdmission, DelegationCallKind};
        let admission = sessions
            .reserve_delegation_call(
                &owner,
                "model:first-queued-turn:1",
                DelegationCallKind::Model,
                &"a".repeat(64),
                desk_diagnose_core::goal::GoalUsage {
                    model_calls: 1,
                    input_tokens: 100,
                    ..Default::default()
                },
                &claim.now,
            )
            .await
            .unwrap();
        assert!(matches!(admission, CallAdmission::Reserved(_)));
        assert!(sessions.claim_turn(claim).await.is_err());
        assert!(
            main_request::recovery_heads(&db, 0, 4)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(receipt(db.clone(), None).await.is_empty());
        let committed = receipt(db.clone(), Some(row.request_id.clone())).await;
        assert_eq!(
            committed[0].question, None,
            "committed text lives in the session"
        );
    }

    #[tokio::test]
    async fn steering_promotes_in_place_and_preserves_queue_order() {
        verify_steering(true).await;
        verify_steering(false).await;
    }

    async fn verify_steering(personal: bool) {
        use crate::{issue_connections, model_provider};
        use desk_agent_protocol::ai_agent::{AgentInputIntent, AiAgentAsk};
        use desk_diagnose_core::seam::{ClaimTurnParams, SessionSeam};
        let directory = tempfile::tempdir().unwrap();
        let db = file_db(&directory.path().join("steering.sqlite")).await;
        let store = SignalAgentRunEventStore::new(db.clone());
        let mut config = model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("model".into()),
            base_url: Some("https://example.invalid/v1".into()),
            api_key: Some("fixture-key".into()),
            max_context_tokens: Some(131_072),
            ..Default::default()
        };
        model_provider::save(&db, config.clone()).await.unwrap();
        let destination = model_provider::load(&db)
            .await
            .unwrap()
            .destination_identity()
            .unwrap();
        let make = |id: &str| {
            let mut first = goal_input(id, id, id);
            first.message = desk_diagnose_core::model_message_labels::model_bound_user_message(
                id.into(),
                id.into(),
                destination.clone(),
            )
            .unwrap();
            if personal {
                first.device_id.clear();
                first.run_id = desk_diagnose_core::conversation_key::derive_agent_conversation_key(
                    &first.actor_id,
                    desk_diagnose_core::conversation_key::AgentConversationScope::Personal,
                    first.client_conversation_id.as_deref().unwrap(),
                );
            }
            first
        };
        let first = make("original");
        let ack = store.append_user_followup(&first).await.unwrap();
        let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .with_client_metadata(first.client_conversation_id.clone(), first.surface)
            .with_expected_input_revision(ack.input_revision);
        let mut running = sessions
            .claim_turn(ClaimTurnParams {
                conversation_id: first.run_id.clone(),
                actor_id: first.actor_id.clone(),
                device_id: first.device_id.clone(),
                policy_revision: first.policy_revision,
                current_pdp_scope: first.current_scope.clone(),
                turn_id: "turn-original".into(),
                request_id: None,
                connection_id: None,
                trigger_origin: desk_diagnose_core::session::TriggerOrigin::User,
                now: first.created_at.clone(),
            })
            .await
            .unwrap();

        let earlier = running.steer_target().unwrap();
        running.steering_phase = running.version + 1;
        sessions.save(&mut running).await.unwrap();
        let target = running.steer_target().unwrap();
        assert!(earlier.phase_version < target.phase_version);
        use desk_signal_facade::mcp_client::settings::{
            IssueConnectionUpdate, IssueConnectionsUpdate,
        };
        let selection = desk_agent_protocol::external_tools::IssueSelection {
            connection_ref: "forge".into(),
            owner: "org".into(),
            repository: "project".into(),
            issue_number: 4,
        };
        let issue = desk_diagnose_core::external_tools::IssueAccess {
            connection_ref: selection.connection_ref.clone(),
            target: desk_diagnose_core::external_tools::IssueTarget {
                platform: desk_agent_protocol::external_tools::IssuePlatform::Gitea,
                instance: "https://forge.test/".into(),
                account_id: 3,
                repository_id: 42,
                owner: selection.owner.clone(),
                repository: selection.repository.clone(),
                issue_number: selection.issue_number,
                issue_id: 82,
                private: true,
                internal: false,
            },
        };
        let grants = issue_connections::update(
            &db,
            &IssueConnectionsUpdate {
                expected_revision: 0,
                connections: vec![IssueConnectionUpdate {
                    platform: issue.target.platform,
                    connection_ref: issue.connection_ref.clone(),
                    name: "Fixture".into(),
                    enabled: true,
                    instance_url: issue.target.instance.clone(),
                    mcp_url: "https://forge.test/mcp".into(),
                    allowed_actor_ids: vec![first.actor_id.clone()],
                    token: Some("fixture-token".into()),
                    extra_ca_pem: None,
                }],
            },
        )
        .await
        .unwrap();
        assert!(
            grants
                .connection_for_issue(&first.actor_id, &issue)
                .is_some()
        );
        let mut queued = vec![];
        for id in ["first", "second", "third", "immediate"] {
            let mut request = make(id);
            let mut reads = ReadContextSelection::capture(&[], &request.current_scope).unwrap();
            let mut selected_issues = Vec::new();
            if id == "second" || (personal && id == "immediate") {
                reads.external_issues.push(issue.clone());
                selected_issues.push(selection.clone());
            }
            request.read_context = Some(reads);
            let ask = AiAgentAsk {
                selected_issues,
                question: request.message.text.clone(),
                client_message_id: request.message.message_id.clone(),
                client_timezone: request.client_timezone.clone(),
                conversation_id: request.client_conversation_id.clone(),
                intent: if id == "immediate" {
                    AgentInputIntent::Steer {
                        expected: target.clone(),
                    }
                } else {
                    Default::default()
                },
                ..Default::default()
            };
            let OwnerAdmissionResult::Queued { row, .. } = store
                .admit_user_input(
                    &request,
                    None,
                    OwnerAdmission::Enqueue {
                        ask: &ask,
                        limit: 3,
                        reply_connection_id: Some("browser"),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("missing owner receipt")
            };
            queued.push((request, row.request_id));
        }
        config.connection_revision += 1;
        model_provider::save(&db, config.clone()).await.unwrap();
        let (request, request_id) = &queued[2];
        let error = store
            .admit_user_input(
                request,
                None,
                OwnerAdmission::Promote {
                    request_id,
                    expected: &target,
                },
            )
            .await
            .err()
            .expect("changed gateway must reject promotion");
        assert_eq!(error.message, "queued input model destination changed");
        config.connection_revision -= 1;
        model_provider::save(&db, config).await.unwrap();
        issue_connections::update(
            &db,
            &IssueConnectionsUpdate {
                expected_revision: grants.revision,
                connections: vec![],
            },
        )
        .await
        .unwrap();
        let (request, request_id) = &queued[1];
        let error = store
            .admit_user_input(
                request,
                None,
                OwnerAdmission::Promote {
                    request_id,
                    expected: &target,
                },
            )
            .await
            .err()
            .expect("revoked issue access must reject promotion");
        assert_eq!(error.message, "queued input issue access changed");
        for (_, id) in &queued[1..=2] {
            let row = main_request::load(&db, &first.actor_id, &first.run_id, id)
                .await
                .unwrap()
                .unwrap();
            assert!(row.input_revision.is_none() && row.steer_target_json.is_none());
            assert!(main_request::steering::can_promote(
                &row,
                jiff::Timestamp::now().as_millisecond()
            ));
        }
        for (index, submitted) in [(2, &earlier), (0, &target)] {
            let (request, request_id) = &queued[index];
            let admission = OwnerAdmission::Promote {
                request_id,
                expected: submitted,
            };
            store
                .admit_user_input(request, None, admission)
                .await
                .unwrap();
            let receipt =
                main_request::receipts(&db, &first.actor_id, &first.run_id, Some(request_id))
                    .await
                    .unwrap()
                    .pop()
                    .unwrap();
            assert_eq!(receipt.steer_target.as_ref(), Some(submitted));
            assert_eq!(receipt.steering_head_id.as_ref(), Some(&queued[3].1));
            assert!(!receipt.can_steer);
        }
        let waiting = main_request::receipts(&db, &first.actor_id, &first.run_id, None)
            .await
            .unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].request_id, queued[1].1);
        assert!(
            main_request::recovery_heads(&db, 0, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let heads = main_request::steering::next_page(&db, 0, 10).await.unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].request_id, queued[3].1);
        let driver = main_request::steering::driver(&db, heads[0].clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(driver.request_id, queued[0].1);
        assert_eq!(driver.input_revision, Some(4));
        let mut conflict = queued[0].0.clone();
        if personal {
            conflict.read_context = None;
        } else {
            let desktop = desk_diagnose_core::ai_agent::ai_agent_provider_registry_ref()
                .capability_for_tool("app_list")
                .unwrap();
            conflict
                .current_scope
                .granted
                .push(desktop.required_capability);
            conflict
                .read_context
                .as_mut()
                .unwrap()
                .tool_names
                .push(desktop.wire.tool_name.clone());
        }
        let activation = OwnerAdmission::Activate {
            request_id: &driver.request_id,
            issue_source: None,
        };
        let (replay, reason) = main_request::steering::stream::attempt(
            &driver,
            store.admit_user_input(&conflict, None, activation),
        )
        .await;
        assert_eq!(
            replay.err().expect("unmatched receipt").message,
            "input receipt conflicts with the accepted message or context"
        );
        assert_eq!(
            reason,
            desk_agent_protocol::ai_agent::MainRequestFailure::SourceUnavailable
        );
        let (replay, _) = main_request::steering::stream::attempt(
            &driver,
            store.admit_user_input(&queued[0].0, None, activation),
        )
        .await;
        replay.unwrap();
        desk_diagnose_core::future::boxed(|| reclaimed_steering_budget(&db, &first.run_id)).await;
        main_request::steering::run(&db, &first.run_id, Some(1), async {
            assert!(main_request::steering::superseded().await);
            assert!(main_request::steering::release_on(&db, None).await.is_err());
        })
        .await;
        main_request::steering::run(&db, &first.run_id, Some(4), async {
            assert!(!main_request::steering::superseded().await);
            let txn = db.begin().await.unwrap();
            main_request::steering::release_on(&txn, None)
                .await
                .unwrap();
            assert_eq!(
                main_request::recovery_heads(&txn, 0, 10).await.unwrap()[0].request_id,
                queued[1].1
            );
            txn.rollback().await.unwrap();
        })
        .await;
        desk_diagnose_core::future::boxed(|| steering_stop::verify(&db, &queued, personal)).await;
    }

    // Simulate a new lease over the same pre-dispatch input and stable turn.
    // Roll the fixture back so normal queue recovery is tested independently.
    async fn reclaimed_steering_budget(db: &DatabaseConnection, conversation: &str) {
        use crate::agent_subagent_store::{
            BudgetAdmission, SubAgentStore, reserve_call_budget_on, settle_budget_on,
        };
        use crate::entity::agent_delegation_group as groups;
        use desk_agent_data_store::delegation_budget::BudgetSettlement;
        use desk_diagnose_core::subagent::{budget::Usage, reservation::DelegationCallKind};
        use sea_orm::sea_query::Expr;
        for kind in [
            DelegationCallKind::Model,
            DelegationCallKind::ContextSummary,
        ] {
            let txn = db.begin().await.unwrap();
            let row = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(conversation))
                .one(&txn)
                .await
                .unwrap()
                .unwrap();
            let mut session = PersistedAgentSession::decode_boxed_json(&row.state_json).unwrap();
            let now = row.lease_deadline.unwrap().timestamp_millis() - 1;
            let budget = session.adjustment_budget_group_id.clone().unwrap();
            session.current_turn_id = Some("steer-recovered".into());
            session.bind_adjustments("steer-recovered").unwrap();
            let mut previous = None;
            for attempt in 0..3 {
                session.lease_token += 1;
                session.version += 1;
                agent_session::Entity::update_many()
                    .filter(agent_session::Column::Id.eq(row.id))
                    .col_expr(agent_session::Column::Version, Expr::value(session.version))
                    .col_expr(
                        agent_session::Column::LeaseToken,
                        Expr::value(session.lease_token as i64),
                    )
                    .col_expr(
                        agent_session::Column::StateJson,
                        Expr::value(session.encode_json_for_storage().unwrap()),
                    )
                    .exec(&txn)
                    .await
                    .unwrap();
                let upper = Usage {
                    model_calls: 1,
                    tool_calls: 0,
                    tokens: if attempt == 0 { 100 } else { 120 },
                };
                let result = reserve_call_budget_on(
                    &txn,
                    &session,
                    "model:steer-recovered:1",
                    kind,
                    &"a".repeat(64),
                    upper,
                    None,
                    now,
                )
                .await
                .unwrap();
                if attempt == 2 {
                    assert!(
                        matches!(result, BudgetAdmission::Settled(_, _)),
                        "a dispatched call cannot be reopened"
                    );
                    break;
                }
                let BudgetAdmission::Reserved(reservation) = result else {
                    panic!("new lease must be able to prepare an unsent call")
                };
                if let Some(old) = &previous {
                    assert!(
                        settle_budget_on(
                            &txn,
                            old,
                            BudgetSettlement::Known(Usage::default()),
                            now,
                        )
                        .await
                        .is_err(),
                        "a late release must not cancel the new lease's reservation"
                    );
                    assert!(
                        SubAgentStore::link_model_receipt_on(&txn, old, "old", now)
                            .await
                            .is_err()
                    );
                    SubAgentStore::link_model_receipt_on(&txn, &reservation, "new", now)
                        .await
                        .unwrap();
                    settle_budget_on(&txn, &reservation, BudgetSettlement::Known(upper), now)
                        .await
                        .unwrap();
                } else if kind == DelegationCallKind::ContextSummary {
                    settle_budget_on(
                        &txn,
                        &reservation,
                        BudgetSettlement::Known(Usage::default()),
                        now,
                    )
                    .await
                    .unwrap();
                }
                previous = Some(reservation);
            }
            let group = groups::Entity::find()
                .filter(groups::Column::GroupId.eq(budget))
                .one(&txn)
                .await
                .unwrap()
                .unwrap();
            let ledger = desk_agent_data_store::delegation_group::decode_group(&group)
                .unwrap()
                .budget;
            assert_eq!(ledger.outstanding, Usage::default());
            assert_eq!(
                ledger.charged,
                Usage {
                    model_calls: 1,
                    tool_calls: 0,
                    tokens: 120
                }
            );
            txn.rollback().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_queued_input_behind_an_earlier_request_waits() {
        let directory = tempfile::tempdir().unwrap();
        let db = file_db(&directory.path().join("waiting.sqlite")).await;
        let events = SignalAgentRunEventStore::new(db.clone());
        let mut first = params("first-event", "first-input", "First request");
        first.device_id.clear();
        first.policy_revision = desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
        first.run_id = desk_diagnose_core::conversation_key::derive_agent_conversation_key(
            &first.actor_id,
            desk_diagnose_core::conversation_key::AgentConversationScope::Personal,
            first.client_conversation_id.as_deref().unwrap(),
        );
        first.read_context =
            Some(ReadContextSelection::capture(&[], &first.current_scope).unwrap());
        let mut second = first.clone();
        second.event_id = "second-event".into();
        second.message = params("second-event", "second-input", "Second request").message;
        let mut outcomes = Vec::new();
        for input in [&first, &second] {
            let ask = desk_agent_protocol::ai_agent::AiAgentAsk {
                question: input.message.text.clone(),
                client_message_id: input.message.message_id.clone(),
                client_timezone: input.client_timezone.clone(),
                conversation_id: input.client_conversation_id.clone(),
                ..Default::default()
            };
            let OwnerAdmissionResult::Queued { waiting, .. } = events
                .admit_user_input(
                    input,
                    None,
                    OwnerAdmission::Enqueue {
                        ask: &ask,
                        limit: 4,
                        reply_connection_id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected queued input")
            };
            outcomes.push(waiting);
        }
        assert_eq!(outcomes, [Some(false), Some(true)]);
        let questions = main_request::receipts(&db, &first.actor_id, &first.run_id, None)
            .await
            .unwrap()
            .into_iter()
            .map(|receipt| receipt.question)
            .collect::<Vec<_>>();
        assert_eq!(
            questions,
            [Some("First request".into()), Some("Second request".into())]
        );
    }

    #[tokio::test]
    async fn collaboration_replay_validates_the_original_input_before_reporting_supersession() {
        let dir = tempfile::tempdir().unwrap();
        let db = file_db(&dir.path().join("replay.db")).await;
        let store = SignalAgentRunEventStore::new(db.clone());
        let input = params("event-1", "message-1", "first");
        let receipt = store.append_user_followup(&input).await.unwrap();
        let row = agent_run_event::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let session = agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let mut state = PersistedAgentSession::decode_json(&session.state_json).unwrap();
        state.conversation[0].owner_input_kind = Some(
            desk_diagnose_core::chat::OwnerInputKind::SupersededCollaboration {
                previous: receipt.input_revision,
                replacement: 2,
            },
        );
        assert!(
            ack_from_existing(&row, &input, &state)
                .unwrap()
                .already_handled
        );
        assert!(
            ack_from_existing(&row, &params("event-1", "message-1", "changed"), &state).is_err()
        );
    }

    #[tokio::test]
    async fn durable_ack_is_idempotent_and_survives_file_reopen() {
        let path =
            std::env::temp_dir().join(format!("ladm-agent-run-event-{}.db", uuid::Uuid::new_v4()));
        let db = file_db(&path).await;
        let store = SignalAgentRunEventStore::new(db.clone());
        let first = store
            .append_user_followup(&params("event-1", "message-1", "first"))
            .await
            .unwrap();
        let duplicate = store
            .append_user_followup(&params("event-1", "message-1", "first"))
            .await
            .unwrap();
        assert_eq!(duplicate.event_seq, first.event_seq);
        assert!(first.newly_appended);
        assert!(!duplicate.newly_appended);
        assert!(!duplicate.already_handled);
        let second = store
            .append_user_followup(&params("event-2", "message-2", "second"))
            .await
            .unwrap();
        assert_eq!((first.input_seq, second.input_seq), (1, 2));
        assert_eq!((first.input_revision, second.input_revision), (1, 2));
        db.close().await.unwrap();

        let reopened = file_db(&path).await;
        let store = SignalAgentRunEventStore::new(reopened.clone());
        let events = store.user_followups_after("run-1", 0, 128).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].message_id, "message-1");
        assert_eq!(events[1].input_seq, 2);
        let row = agent_session::Entity::find()
            .one(&reopened)
            .await
            .unwrap()
            .unwrap();
        let session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        assert_eq!(
            serde_json::to_value(&session).unwrap()["agent_request_targets"],
            serde_json::json!({
                "input_revision": 2,
                "targets": [{"device_id": "device-1", "reference": "device-1"}],
            })
        );
        assert!(session.admits_agent_device("device-1"));
        assert!(!session.admits_agent_device("other-device"));
        assert_eq!(session.latest_input_seq, 2);
        assert_eq!(session.input_revision, 2);
        assert_eq!(session.handled_input_seq, 0);
        assert_eq!(session.conversation.len(), 2);
        reopened.close().await.unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn foreign_actor_cannot_create_personal_agent_input() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalAgentRunEventStore::new(db.clone());
        let mut input = params(
            "foreign-input-event",
            "foreign-input-message",
            "Investigate this project",
        );
        input.actor_id = "foreign-test-actor".into();
        assert!(store.append_user_followup(&input).await.is_err());
        assert!(
            agent_session::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            agent_run_event::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            crate::entity::agent_runtime::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn accepted_terminal_goal_replays_its_original_snapshot_after_expiry() {
        use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalAgentRunEventStore::new(db);
        let mut params = goal_input("goal-message", "goal-message", "Inspect this output");
        let start = StartUserGoal {
            goal_id: "goal-1".into(),
            previous_completed_goal_id: None,
            model_binding: GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
        };

        let reference = ObjectRef {
            token: "original".into(),
            snapshot_id: "worker".into(),
            object_kind: ObjectKind::TerminalOutput,
        };
        let now = params
            .created_at
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond() as u64;
        let mut selection = desk_diagnose_core::input_read_context::ReadContextSelection::default();
        selection
            .select_terminal(
                &reference,
                &params.message.message_id,
                &params.run_id,
                &params.actor_id,
                &params.device_id,
                &params
                    .message
                    .data_envelope
                    .as_ref()
                    .unwrap()
                    .allowed_destinations[0],
                now,
            )
            .unwrap();
        params
            .current_scope
            .granted
            .push(desk_agent_protocol::Capability::TerminalReadOutput);
        params.read_context = Some(selection.clone());
        let first = store
            .append_user_goal(&params, start.clone())
            .await
            .unwrap();
        assert!(first.newly_appended);
        // A concurrent intake missed the receipt lookup before the first commit.
        params.read_context.as_mut().unwrap().terminal_outputs[0].created_at_unix_ms += 1;
        let parallel = store
            .append_user_goal(&params, start.clone())
            .await
            .unwrap();
        assert!(!parallel.newly_appended);
        assert_eq!(first.input_revision, parallel.input_revision);
        params.read_context.as_mut().unwrap().terminal_outputs[0].expires_at_unix_ms -= 1;
        assert!(
            store
                .append_user_goal(&params, start.clone())
                .await
                .is_err()
        );
        params.created_at = "2026-09-02T00:00:00Z".into();
        let later = params
            .created_at
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond() as u64;
        assert!(selection.terminal_outputs[0].is_active_at(later));
        let changed = ObjectRef {
            token: "changed".into(),
            ..reference.clone()
        };
        for reference in [None, Some(&changed)] {
            assert!(
                store
                    .select_objects(
                        InputSubject::from(&params),
                        &params.event_id,
                        &[],
                        reference,
                        later
                    )
                    .await
                    .is_err()
            );
        }
        let outputs = store
            .select_objects(
                InputSubject::from(&params),
                &params.event_id,
                &[],
                Some(&reference),
                later,
            )
            .await
            .unwrap()
            .1;
        assert_eq!(outputs, selection.terminal_outputs);
        params.read_context.as_mut().unwrap().terminal_outputs = outputs;
        let retry = store
            .append_user_goal(&params, start.clone())
            .await
            .unwrap();
        assert!(!retry.newly_appended);
        assert_eq!(first.input_revision, retry.input_revision);
    }

    #[tokio::test]
    async fn direct_goal_input_and_opening_are_one_idempotent_transaction() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let mut configured = crate::goal_budget_policy::read(&db).await.unwrap().limits;
        configured.model_calls = Some(4);
        configured.deadline_ms = Some(7 * 86_400_000);
        crate::goal_budget_policy::update(
            &db,
            &desk_agent_protocol::ai_agent::goal_budget::UpdateGoalBudgetPolicy {
                expected_revision: 0,
                limits: configured,
                owner_question_timeout_ms:
                    desk_diagnose_core::goal_budget::DEFAULT_OWNER_QUESTION_TIMEOUT_MS,
                device_unavailable_max_ms:
                    desk_diagnose_core::goal_budget::DEFAULT_DEVICE_UNAVAILABLE_MAX_MS,
            },
        )
        .await
        .unwrap();
        let store = SignalAgentRunEventStore::new(db.clone());
        let start = StartUserGoal {
            goal_id: "goal-1".into(),
            previous_completed_goal_id: None,
            model_binding: GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
        };
        let first = store
            .append_user_goal(
                &goal_input("event-goal-input", "message-goal", "Finish the report"),
                start.clone(),
            )
            .await
            .unwrap();
        let retry = store
            .append_user_goal(
                &goal_input("event-goal-input", "message-goal", "Finish the report"),
                start.clone(),
            )
            .await
            .unwrap();
        assert!(first.newly_appended);
        assert!(!retry.newly_appended);
        assert_eq!(first.input_revision, retry.input_revision);
        let goal =
            crate::agent_goal_store::load_for_subject(&db, "run-1", &owner_actor(), "device-1")
                .await
                .unwrap()
                .unwrap();
        assert_eq!(goal.source_message_id, "message-goal");
        assert_eq!(goal.state, desk_diagnose_core::goal::GoalState::Queued);
        assert_eq!(goal.limits.model_calls, 4);
        let mut extended = configured;
        extended.deadline_ms = Some(8 * 86_400_000);
        extended.model_calls = Some(1);
        crate::goal_budget_policy::update(
            &db,
            &desk_agent_protocol::ai_agent::goal_budget::UpdateGoalBudgetPolicy {
                expected_revision: 1,
                limits: extended,
                owner_question_timeout_ms:
                    desk_diagnose_core::goal_budget::DEFAULT_OWNER_QUESTION_TIMEOUT_MS,
                device_unavailable_max_ms:
                    desk_diagnose_core::goal_budget::DEFAULT_DEVICE_UNAVAILABLE_MAX_MS,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            crate::agent_goal_store::continuation_candidates(
                &db,
                goal.deadline_unix_ms + 1,
                8,
                None
            )
            .await
            .unwrap()
            .len(),
            1
        );
        let retry_after_policy_change = store
            .append_user_goal(
                &goal_input("event-goal-input", "message-goal", "Finish the report"),
                start,
            )
            .await
            .unwrap();
        assert!(!retry_after_policy_change.newly_appended);
        let events = agent_run_event::Entity::find()
            .filter(agent_run_event::Column::RunId.eq("run-1"))
            .order_by_asc(agent_run_event::Column::EventSeq)
            .all(&db)
            .await
            .unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["user_followup", "goal_opened"]
        );
        let paused = crate::agent_goal_store::apply_owner_action(
            &db,
            "run-1",
            &owner_actor(),
            "device-1",
            &goal.goal_id,
            goal.state_version,
            desk_diagnose_core::goal::GoalOwnerAction::Pause,
            sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
                i64::try_from(goal.created_at_unix_ms + 1_000).unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(paused.limits.model_calls, 1);
    }

    #[tokio::test]
    async fn reopened_goal_links_only_to_a_completed_goal_in_the_same_conversation() {
        use desk_diagnose_core::goal::GoalControl;
        use sea_orm::TransactionTrait;

        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalAgentRunEventStore::new(db.clone());
        use desk_diagnose_core::seam::{ClaimTurnParams, SessionSeam};
        let original = goal_input("event-1", "message-1", "Original goal");
        let receipt = store.append_user_followup(&original).await.unwrap();
        let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .with_client_metadata(original.client_conversation_id.clone(), original.surface)
            .with_expected_input_revision(receipt.input_revision);
        let mut session = sessions
            .claim_turn(ClaimTurnParams {
                conversation_id: original.run_id.clone(),
                actor_id: original.actor_id.clone(),
                device_id: original.device_id.clone(),
                policy_revision: original.policy_revision,
                current_pdp_scope: original.current_scope.clone(),
                turn_id: "previous-turn".into(),
                request_id: None,
                connection_id: None,
                trigger_origin: desk_diagnose_core::session::TriggerOrigin::User,
                now: original.created_at.clone(),
            })
            .await
            .unwrap();
        session.handled_input_seq = receipt.input_seq;
        session.finish_turn(
            desk_diagnose_core::session::TurnState::Idle,
            original.created_at,
        );
        sessions.save(&mut session).await.unwrap();
        let now = desk_utils::datetime::parse_rfc3339("2026-08-25T00:00:00Z")
            .map(desk_utils::datetime::unix_millis)
            .unwrap() as u64;
        let model_binding = GoalModelBinding {
            connection_id: "gateway".into(),
            connection_revision: 1,
            profile_revision: 1,
            model_id: "model".into(),
        };
        let mut previous = GoalRun::new(
            "old-goal".into(),
            "run-1".into(),
            owner_actor(),
            desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("device-1".into()),
            "device-1".into(),
            "Original goal".into(),
            "message-1".into(),
            GoalOpening::OwnerRequest,
            model_binding.clone(),
            1,
            now,
            GoalLimits::default(),
        )
        .unwrap();
        previous.claim_slice(now + 1).unwrap();
        previous
            .finish_slice(
                1,
                1,
                1,
                &GoalControl::Complete {
                    summary: "Partial result".into(),
                    evidence_ids: vec!["receipt-1".into()],
                },
                true,
                true,
                2,
                vec![],
                now + 2,
            )
            .unwrap();
        let txn = db.begin().await.unwrap();
        crate::agent_goal_store::insert_on(&txn, &previous)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let latest = crate::agent_goal_store::load_latest_completed_for_subject(
            &db,
            "run-1",
            &owner_actor(),
            "device-1",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(latest.goal_id, "old-goal");

        let start = StartUserGoal {
            goal_id: "new-goal".into(),
            previous_completed_goal_id: Some("old-goal".into()),
            model_binding,
        };
        let input = goal_input("event-2", "message-2", "Finish the original goal");
        store.append_user_goal(&input, start.clone()).await.unwrap();
        let new_goal =
            crate::agent_goal_store::load_for_subject(&db, "run-1", &owner_actor(), "device-1")
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            new_goal.previous_completion.as_ref().unwrap().summary,
            "Partial result"
        );
        assert_eq!(
            new_goal.previous_completion.as_ref().unwrap().evidence_ids,
            vec!["receipt-1"]
        );
        assert_eq!(new_goal.used.slices, 0);
        let old = crate::agent_goal_store::load_completed_on(
            &db.begin().await.unwrap(),
            "old-goal",
            "run-1",
            &owner_actor(),
            "device-1",
        )
        .await
        .unwrap();
        assert_eq!(old.used.slices, 1);
        let mut altered = start;
        altered.previous_completed_goal_id = None;
        assert!(store.append_user_goal(&input, altered).await.is_err());
    }

    #[tokio::test]
    async fn owner_goal_controls_are_fenced_and_durable() {
        use desk_diagnose_core::goal::{GoalOwnerAction, GoalState};
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalAgentRunEventStore::new(db.clone());
        store
            .append_user_goal(
                &goal_input(
                    "event-control-input",
                    "message-control",
                    "Finish the report",
                ),
                StartUserGoal {
                    goal_id: "goal-control".into(),
                    previous_completed_goal_id: None,
                    model_binding: GoalModelBinding {
                        connection_id: "gateway".into(),
                        connection_revision: 1,
                        profile_revision: 1,
                        model_id: "model".into(),
                    },
                },
            )
            .await
            .unwrap();
        let opened =
            crate::agent_goal_store::load_for_subject(&db, "run-1", &owner_actor(), "device-1")
                .await
                .unwrap()
                .unwrap();
        let at = |seconds: u32| {
            desk_utils::datetime::parse_rfc3339(&format!("2026-08-25T00:00:{seconds:02}Z"))
                .map(desk_agent_data_store::datetime::to_database)
                .unwrap()
        };
        let paused = crate::agent_goal_store::apply_owner_action(
            &db,
            "run-1",
            &owner_actor(),
            "device-1",
            &opened.goal_id,
            opened.state_version,
            GoalOwnerAction::Pause,
            at(1),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(paused.state, GoalState::Paused(_)));
        assert!(
            crate::agent_goal_store::apply_owner_action(
                &db,
                "run-1",
                &owner_actor(),
                "device-1",
                &opened.goal_id,
                opened.state_version,
                GoalOwnerAction::Cancel,
                at(2),
            )
            .await
            .unwrap()
            .is_none()
        );
        let resumed = crate::agent_goal_store::apply_owner_action(
            &db,
            "run-1",
            &owner_actor(),
            "device-1",
            &opened.goal_id,
            paused.state_version,
            GoalOwnerAction::Resume,
            at(3),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resumed.state, GoalState::Queued);
        let persisted =
            crate::agent_goal_store::load_for_subject(&db, "run-1", &owner_actor(), "device-1")
                .await
                .unwrap()
                .unwrap();
        assert_eq!(persisted.state_version, resumed.state_version);
        assert_eq!(persisted.limits, opened.limits);
    }

    #[tokio::test]
    async fn later_input_revises_goal_and_original_goal_input_stays_idempotent() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalAgentRunEventStore::new(db.clone());
        let start = StartUserGoal {
            goal_id: "goal-1".into(),
            previous_completed_goal_id: None,
            model_binding: GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
        };
        let original = goal_input("event-goal", "message-goal", "Finish the report");
        let first = store
            .append_user_goal(&original, start.clone())
            .await
            .unwrap();
        let mut next = params("event-revision", "message-revision", "Use the new figures");
        next.created_at = "2026-08-25T00:01:00Z".into();
        let revised = store.append_user_followup(&next).await.unwrap();
        let replay = store.append_user_goal(&original, start).await.unwrap();
        assert_eq!(first.input_revision, 1);
        assert_eq!(revised.input_revision, 2);
        assert!(!replay.newly_appended);
        let goal =
            crate::agent_goal_store::load_for_subject(&db, "run-1", &owner_actor(), "device-1")
                .await
                .unwrap()
                .unwrap();
        assert_eq!(goal.input_revision, 2);
        assert_eq!(goal.goal_revision, 1);
        assert_eq!(
            goal.state,
            desk_diagnose_core::goal::GoalState::Waiting(
                desk_diagnose_core::goal::GoalWaitReason::User,
            )
        );
        let events = agent_run_event::Entity::find()
            .filter(agent_run_event::Column::RunId.eq("run-1"))
            .order_by_asc(agent_run_event::Column::EventSeq)
            .all(&db)
            .await
            .unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            vec![
                "user_followup",
                "goal_opened",
                "user_followup",
                "goal_input_received"
            ]
        );
    }

    #[tokio::test]
    async fn newer_user_input_withdraws_an_ai_goal_proposal_atomically() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalAgentRunEventStore::new(db.clone());
        store
            .append_user_followup(&params("first-event", "first-message", "Work on a report"))
            .await
            .unwrap();
        let now_ms = desk_utils::datetime::parse_rfc3339("2026-08-25T00:00:00Z")
            .map(desk_utils::datetime::unix_millis)
            .unwrap() as u64;
        let pending = desk_diagnose_core::goal::GoalOpenRequest::new(
            "proposal".into(),
            "run-1".into(),
            owner_actor(),
            desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("device-1".into()),
            "device-1".into(),
            "first-message".into(),
            1,
            "Finish the report".into(),
            GoalLimits::default(),
            GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
            now_ms,
        )
        .unwrap();
        let txn = db.begin().await.unwrap();
        crate::agent_goal_open_store::insert_on(&txn, &pending)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let mut next = params("next-event", "next-message", "Changed requirements");
        next.created_at = "2026-08-25T00:01:00Z".into();
        let accepted = store.append_user_followup(&next).await.unwrap();
        let row = crate::entity::agent_goal_open_request::Entity::find()
            .filter(crate::entity::agent_goal_open_request::Column::RequestId.eq("proposal"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let stored = crate::agent_goal_open_store::decode(&row).unwrap();
        assert_eq!(stored.state, GoalOpenRequestState::Withdrawn);
        assert_ne!(
            stored.decision_event_id.as_deref(),
            Some(accepted.event_id.as_str())
        );
        let decision = agent_run_event::Entity::find()
            .filter(agent_run_event::Column::EventId.eq(stored.decision_event_id.clone().unwrap()))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(decision.kind, "goal_open_decided");
    }

    #[tokio::test]
    async fn each_client_input_freezes_its_timezone_and_rejects_changed_replays() {
        let dir = tempfile::tempdir().unwrap();
        let db = file_db(&dir.path().join("client-timezones.db")).await;
        let store = SignalAgentRunEventStore::new(db);
        let mut east = params("east-event", "east-message", "昨天做了什么");
        east.created_at = "2026-10-28T17:30:00Z".into();
        east.client_timezone = "Asia/Shanghai".into();
        store.append_user_followup(&east).await.unwrap();
        let mut west = params("west-event", "west-message", "昨天做了什么");
        west.created_at = east.created_at.clone();
        west.client_timezone = "America/Los_Angeles".into();
        store.append_user_followup(&west).await.unwrap();
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(&east.run_id))
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let restored = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        let data = restored.agent_data.as_ref().unwrap();
        assert_eq!(data.current_input_timezone, "America/Los_Angeles");
        assert_eq!(
            data.history_access_scope.as_ref().unwrap().timezone,
            "America/Los_Angeles"
        );
        let records = agent_run_event::Entity::find()
            .filter(agent_run_event::Column::RunId.eq(&east.run_id))
            .filter(agent_run_event::Column::Kind.eq("user_followup"))
            .all(&store.db)
            .await
            .unwrap();
        assert_eq!(records.len(), 2);
        let zones = records.iter().map(|row| serde_json::from_str::<serde_json::Value>(&row.payload_json).unwrap()["client_timezone"].as_str().unwrap().to_owned()).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            zones,
            ["Asia/Shanghai".to_owned(), "America/Los_Angeles".to_owned()]
                .into_iter()
                .collect()
        );
        let origins = crate::entity::agent_origin::Entity::find()
            .all(&store.db)
            .await
            .unwrap();
        assert!(origins.iter().any(
            |row| row.native_id == "east-message" && row.statement_timezone == "Asia/Shanghai"
        ));
        assert!(origins.iter().any(|row| row.native_id == "west-message"
            && row.statement_timezone == "America/Los_Angeles"));
        assert!(
            !store
                .append_user_followup(&east)
                .await
                .unwrap()
                .newly_appended
        );
        let mut changed = east.clone();
        changed.client_timezone = "America/Los_Angeles".into();
        assert!(store.append_user_followup(&changed).await.is_err());
    }

    #[tokio::test]
    async fn explicit_skill_body_survives_followup_in_private_history_only() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalAgentRunEventStore::new(db);
        let mut first = params("evt-first", "first", "analysis");
        first.explicit_skills = vec![desk_agent_protocol::ai_agent::ExplicitSkillInvocation {
            skill_ref: "bundled/issue-analysis".into(),
            arguments: Some("one-time-only".into()),
        }];
        store.append_user_followup(&first).await.unwrap();
        store
            .append_user_followup(&params("evt-next", "next", "continue"))
            .await
            .unwrap();
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(&first.run_id))
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let restored = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        assert!(restored.skills.uses(restored.input_revision).is_empty());
        assert!(
            !serde_json::to_string(&restored.conversation)
                .unwrap()
                .contains("# Issue analysis")
        );
        let history =
            desk_diagnose_core::session::encode_history_chunk(&restored.conversation).unwrap();
        assert_eq!(history.matches("# Issue analysis").count(), 1);
        assert!(!history.contains("one-time-only"));
    }

    #[tokio::test]
    async fn explicit_skills_activate_and_fail_closed_when_removed_while_queued() {
        use desk_agent_data_store::skill_store::service;
        use desk_agent_protocol::ai_agent::{
            ExplicitSkillInvocation, skill::SkillCreate, skill::SkillPackageInput,
            skill::SkillUpdate,
        };

        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalAgentRunEventStore::new(db.clone());
        let actor = owner_actor();
        let txn = crate::db::begin_write(&db, desk_agent_data_store::entity::agent_skill::Entity)
            .await
            .unwrap();
        let assets_port = crate::agent_skills::assets::SignalSkillAssetPort::default();
        let saved = service::create_from_input_on(
            &txn,
            &crate::agent_skills::personal_scope(),
            &SkillCreate {
                package: SkillPackageInput {
                    skill_md: Some(
                        "---\nname: my-deploy\ndescription: Deploy\n---\nDeploy $1.\n".into(),
                    ),
                    ..Default::default()
                },
                scan_id: None,
            },
            &assets_port,
            10,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();

        // Enqueue succeeds while enabled.
        let mut p = params("evt-skill-q", "msg-skill-q", "run my-deploy");
        p.read_context = Some(ReadContextSelection::capture(&[], &p.current_scope).unwrap());
        p.explicit_skills = vec![ExplicitSkillInvocation {
            skill_ref: "personal/my-deploy".into(),
            arguments: Some("prod".into()),
        }];
        let ask = desk_agent_protocol::ai_agent::AiAgentAsk {
            question: p.message.text.clone(),
            client_message_id: p.message.message_id.clone(),
            client_timezone: p.client_timezone.clone(),
            conversation_id: p.client_conversation_id.clone(),
            explicit_skills: p.explicit_skills.clone(),
            ..Default::default()
        };
        let OwnerAdmissionResult::Queued { row: queued, .. } = store
            .admit_user_input(
                &p,
                None,
                OwnerAdmission::Enqueue {
                    ask: &ask,
                    limit: 4,
                    reply_connection_id: None,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected queued explicit skill request");
        };
        assert!(
            explicit_skills_available(&db, &actor, true, &p.explicit_skills)
                .await
                .unwrap()
        );
        // External / non-owner sources must reject personal/* explicit skills.
        assert!(
            !explicit_skills_available(&db, &actor, false, &p.explicit_skills)
                .await
                .unwrap()
        );

        // Disable skill while queued: pre-check & activation both reject as SourceRejected.
        let txn = crate::db::begin_write(&db, desk_agent_data_store::entity::agent_skill::Entity)
            .await
            .unwrap();
        service::update_from_input_on(
            &txn,
            &crate::agent_skills::personal_scope(),
            &saved.skill.skill_id,
            &SkillUpdate {
                expected_revision: saved.skill.revision,
                enabled: Some(false),
                origin: None,
                package: None,
                scan_id: None,
            },
            &assets_port,
            20,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();

        assert!(
            !explicit_skills_available(&db, &actor, true, &p.explicit_skills)
                .await
                .unwrap()
        );
        assert!(matches!(
            store
                .admit_user_input(
                    &p,
                    None,
                    OwnerAdmission::Activate {
                        issue_source: None,
                        request_id: &queued.request_id,
                    },
                )
                .await
                .unwrap(),
            OwnerAdmissionResult::SourceRejected
        ));
    }
}
