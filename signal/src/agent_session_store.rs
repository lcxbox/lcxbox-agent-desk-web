//! SQLite-backed agent sessions for the single-node OSS signal central brain.

use crate::config::connection::DatabaseConnection;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
mod agent_memory;
mod agent_search;
mod agent_snapshot;
mod claim;
mod deletion;
#[cfg(test)]
mod delivery_tests;
mod management;
mod title;
pub(crate) use management::retire_unsupported_sessions;
mod file_scope;
mod group_grants;
pub(crate) mod history_save;
mod live_context;
mod object_context;
pub use live_context::UpdateLiveContext;
pub(crate) mod permission_receipt;
pub mod permission_resume;
mod subagents;
pub use object_context::UpdateObjectContext;
pub use permission_receipt::{PermissionDecisionOutcome, PermissionDecisionSubject};

use async_trait::async_trait;
use desk_agent_protocol::capability_grant::CAPABILITY_GRANT_SCHEMA_VERSION;
use desk_agent_protocol::{AgentError, AgentErrorKind, AgentScope};
use desk_diagnose_core::context_attachment::ContextAttachment;
#[cfg(test)]
use desk_diagnose_core::context_attachment::{AttachmentRuntimeBinding, AttachmentState};
use desk_diagnose_core::dynamic_run::{
    AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEventKind, PermissionRequestedEvent,
    TaskStatusUpdatedEvent,
};
use desk_diagnose_core::goal::GoalLedgerEvent;
pub use desk_diagnose_core::permission_grant::PermissionGrantIssuanceContext;
use desk_diagnose_core::permission_grant::{build_permission_grants, permission_device_id};
use desk_diagnose_core::seam::{ClaimError, ClaimTurnParams, SessionSeam};
use desk_diagnose_core::session::{
    ActionIdentity, AgentSessionSurface, ExecutionState, PendingAutoTrigger, PersistedAgentSession,
    RecoveryVerdict, TurnClaimError, TurnState, WorkKind,
};
use sea_orm::DbErr;
use sea_orm::QueryTrait;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    TransactionTrait,
};
use sha2::{Digest, Sha256};

use crate::entity::{
    agent_capability_grant, agent_exec_task, agent_goal_run, agent_run_event, agent_session,
};

pub(crate) const LEASE_TTL_SECS: i64 = 90;
const CLAIM_ATTEMPTS: usize = 5;

enum PermissionDecisionAuthority<'a> {
    /// `stale_target` is set when the deciding host found the request's frozen
    /// device target no longer current.
    Owner {
        stale_target: Option<desk_diagnose_core::permission_grant::StaleApprovalTarget>,
    },
    NoReview {
        policy: desk_diagnose_core::agent_approval_mode::UnattendedCapabilityPolicy,
    },
    Ai {
        candidates: &'a [desk_diagnose_core::approval_review::ApprovalReviewCandidate],
        unstarted_failures:
            &'a [desk_diagnose_core::dynamic_run::SystemPermissionDecisionEvidence],
    },
}

#[derive(Clone)]
pub struct SignalAgentSessionStore {
    db: DatabaseConnection,
    client_conversation_id: Option<String>,
    surface: AgentSessionSurface,
    context_selection: Option<ContextSelectionClaim>,
    expected_input_revision: Option<u64>,
    pub(crate) desktop_guard:
        Option<std::sync::Arc<crate::desktop_assistance::CollaborationTurnGuard>>,
    queued_input: Option<(String, String)>,
    work_event: Option<String>,
    permission_resume: Option<permission_resume::ClaimBinding>,
    /// The decided request a `ProposalDecision` claim resumes after.
    decision_resume: Option<(desk_diagnose_core::proposal_review::DecisionKind, String)>,
    /// Optional connection map enabling immediate unattended decision + resume
    /// when a collaboration root commits an eligible no-review proposal (`H2`).
    immediate_no_review_connections:
        Option<actix_web::web::Data<desk_signal_facade::model::connection::SharedConnectionMap>>,
}

pub use desk_diagnose_core::live_context::ContextSelectionClaim;

impl SignalAgentSessionStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            client_conversation_id: None,
            surface: AgentSessionSurface::Unknown,
            context_selection: None,
            expected_input_revision: None,
            desktop_guard: None,
            queued_input: None,
            work_event: None,
            permission_resume: None,
            decision_resume: None,
            immediate_no_review_connections: None,
        }
    }

    pub fn with_immediate_no_review_connections(
        mut self,
        connections: actix_web::web::Data<
            desk_signal_facade::model::connection::SharedConnectionMap,
        >,
    ) -> Self {
        self.immediate_no_review_connections = Some(connections);
        self
    }

    pub fn with_client_metadata(
        mut self,
        client_conversation_id: Option<String>,
        surface: AgentSessionSurface,
    ) -> Self {
        self.client_conversation_id = client_conversation_id;
        self.surface = surface;
        self
    }

    pub fn with_context_selection(mut self, selection: ContextSelectionClaim) -> Self {
        self.context_selection = Some(selection);
        self
    }

    /// Bind the prepared tools to the input they were built for, not a later
    /// follow-up that happens to win the session before the claim CAS.
    pub fn with_expected_input_revision(mut self, revision: u64) -> Self {
        self.expected_input_revision = Some(revision);
        self
    }

    pub fn with_queued_input(mut self, request_id: String, message_id: String) -> Self {
        self.queued_input = Some((request_id, message_id));
        self
    }

    pub(crate) fn with_work_event(mut self, event_id: String) -> Self {
        self.work_event = Some(event_id);
        self
    }

    /// Claim the turn that resumes after the decision of `request_id`. The
    /// claim clears the pause and starts the resume record atomically.
    pub(crate) fn with_decision_resume(
        mut self,
        kind: desk_diagnose_core::proposal_review::DecisionKind,
        request_id: String,
    ) -> Self {
        self.decision_resume = Some((kind, request_id));
        self
    }

    fn reconcile_context_selection(
        &self,
        session: &mut PersistedAgentSession,
    ) -> Result<bool, AgentError> {
        match &self.context_selection {
            Some(selection) if !session.device_id.is_empty() => {
                let device_id = session.device_id.clone();
                desk_diagnose_core::live_context::reconcile_live_context(
                    session, &device_id, selection,
                )
            }
            _ => Ok(false),
        }
    }

    #[cfg(test)]
    /// Test fixture adapter for prepared live selections.
    pub async fn update_context_selection(
        &self,
        conversation_id: &str,
        actor_id: &str,
        device_id: &str,
        client_request_id: &str,
        now: &str,
    ) -> Result<bool, AgentError> {
        let selection = self
            .context_selection
            .clone()
            .ok_or_else(|| internal("Missing live context selection"))?;
        self.update_live_context(&UpdateLiveContext {
            run_id: conversation_id.into(),
            actor_id: actor_id.into(),
            device_id: device_id.into(),
            update: desk_agent_protocol::ai_agent::AiAgentContextUpdate {
                conversation_target:
                    desk_agent_protocol::ai_agent::AiAgentConversationTarget::FixedDevice,
                conversation_id: self
                    .client_conversation_id
                    .clone()
                    .ok_or_else(|| internal("Missing client conversation"))?,
                client_request_id: client_request_id.into(),
                selected_capability_ids: selection.selected_capability_ids.clone(),
            },
            selection: Some(selection),
            created_at: now.into(),
        })
        .await
    }
}

mod delivery;
mod expiry;
mod listing;
mod permission_decision;
mod snapshot;

pub(crate) use desk_agent_data_store::session_projection::AgentSessionProjection;

pub(crate) fn apply_projection_to_update(
    update: sea_orm::UpdateMany<agent_session::Entity>,
    proj: &AgentSessionProjection,
) -> sea_orm::UpdateMany<agent_session::Entity> {
    update
        .col_expr(
            agent_session::Column::FirstQuestion,
            Expr::value(proj.first_question.clone()),
        )
        .col_expr(
            agent_session::Column::ClientConversationId,
            Expr::value(proj.client_conversation_id.clone()),
        )
        .col_expr(
            agent_session::Column::Surface,
            Expr::value(proj.surface.clone()),
        )
        .col_expr(agent_session::Column::IsMain, Expr::value(proj.is_main))
        .col_expr(
            agent_session::Column::IsWorkbench,
            Expr::value(proj.is_workbench),
        )
        .col_expr(
            agent_session::Column::TurnState,
            Expr::value(proj.turn_state.clone()),
        )
        .col_expr(
            agent_session::Column::HasDecisionPause,
            Expr::value(proj.has_decision_pause),
        )
        .col_expr(
            agent_session::Column::HasTerminalPermissionWait,
            Expr::value(proj.has_terminal_permission_wait),
        )
        .col_expr(
            agent_session::Column::HasOpenQuestion,
            Expr::value(proj.has_open_question),
        )
        .col_expr(
            agent_session::Column::WaitingDeviceRef,
            Expr::value(proj.waiting_device_ref.clone()),
        )
        .col_expr(
            agent_session::Column::PendingApprovalCount,
            Expr::value(proj.pending_approval_count),
        )
        .col_expr(
            agent_session::Column::InputRevision,
            Expr::value(proj.input_revision),
        )
        .col_expr(
            agent_session::Column::MessageCount,
            Expr::value(proj.message_count),
        )
}

pub(crate) fn apply_projection_to_active(
    active: &mut agent_session::ActiveModel,
    proj: &AgentSessionProjection,
) {
    active.first_question = Set(proj.first_question.clone());
    active.client_conversation_id = Set(proj.client_conversation_id.clone());
    active.surface = Set(proj.surface.clone());
    active.is_main = Set(proj.is_main);
    active.is_workbench = Set(proj.is_workbench);
    active.turn_state = Set(proj.turn_state.clone());
    active.has_decision_pause = Set(proj.has_decision_pause);
    active.has_terminal_permission_wait = Set(proj.has_terminal_permission_wait);
    active.has_open_question = Set(proj.has_open_question);
    active.waiting_device_ref = Set(proj.waiting_device_ref.clone());
    active.pending_approval_count = Set(proj.pending_approval_count);
    active.input_revision = Set(proj.input_revision);
    active.message_count = Set(proj.message_count);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventAppend {
    Appended,
    AlreadyPresent,
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionInput {
    Command {
        input_revision: u64,
        control_revision: u64,
        /// The task row ran as a background service.
        service: bool,
        /// The device the command was dispatched to.
        device_id: String,
        /// The turn that dispatched the command; a subagent's continuation
        /// follows it.
        turn_id: String,
    },
    Provider {
        input_revision: u64,
    },
}

impl CompletionInput {
    fn origin(
        &self,
        kind: WorkKind,
    ) -> desk_agent_data_store::main_request::delivery::CompletionOrigin<'_> {
        use desk_agent_data_store::main_request::delivery::CompletionOrigin;
        match self {
            Self::Command {
                input_revision,
                control_revision,
                service,
                device_id,
                ..
            } => CompletionOrigin {
                kind,
                service: *service,
                input_revision: *input_revision,
                control_revision: Some(*control_revision),
                device_id: Some(device_id),
            },
            Self::Provider { input_revision } => CompletionOrigin {
                kind,
                service: false,
                input_revision: *input_revision,
                control_revision: None,
                device_id: None,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub interactive_message_id: Option<String>,
    pub input_reports: Vec<desk_agent_protocol::exec::InputFileReport>,
    pub steer_target: Option<desk_agent_protocol::ai_agent::SteerTarget>,
    pub steering_members: Vec<desk_agent_protocol::ai_agent::SteerMember>,
    pub temporary_conversation: Option<bool>,
    pub control_revision: u64,
    pub main_stopped: bool,
    pub subagents: desk_agent_protocol::ai_agent::subagent::AiAgentDelegationSnapshot,
    pub file_scope: desk_diagnose_core::file_scope::SessionFileScope,
    pub decision_pause: Option<desk_diagnose_core::proposal_review::DecisionPause>,
    pub terminal_error: Option<desk_agent_protocol::AgentError>,
    pub context_usage: Option<desk_diagnose_core::context_usage::ContextUsage>,
    pub client_conversation_id: Option<String>,
    pub session_generation: i64,
    pub seq: i64,
    pub active: bool,
    pub request_id: Option<String>,
    pub active_execution_generation: Option<String>,
    pub unresolved_action: Option<ActionIdentity>,
    pub latest_input_seq: u64,
    pub input_revision: u64,
    pub handled_input_seq: u64,
    pub last_event_seq: u64,
    pub scope_snapshot: AgentScope,
    pub task_status_projection: Option<desk_diagnose_core::dynamic_run::TaskStatusProjection>,
    pub permission_requests: Vec<desk_diagnose_core::dynamic_run::PermissionRequest>,
    pub permission_decisions: Vec<desk_diagnose_core::dynamic_run::PermissionDecisionProjection>,
    pub visual_evidence: Vec<desk_agent_protocol::visual_evidence::VisualEvidenceFrame>,
    pub messages: Vec<desk_diagnose_core::chat::ChatMessage>,
    pub context_notices: Vec<desk_diagnose_core::model_context::ContextNotice>,
    pub context_attachments: Vec<ContextAttachment>,
    pub device_aliases: std::collections::BTreeMap<String, String>,
    pub owner_uploads: Vec<desk_diagnose_core::session::OwnerUploadRef>,
    pub device_uploads: Vec<desk_diagnose_core::session::DeviceUploadRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub session_id: String,
    pub client_conversation_id: Option<String>,
    pub title: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub active: bool,
    pub message_count: usize,
}

fn snapshot_from_row(row: agent_session::Model) -> Result<SessionSnapshot, AgentError> {
    let session = PersistedAgentSession::decode_json(&row.state_json)
        .map_err(|e| internal(format!("decode agent session snapshot: {e}")))?;
    Ok(snapshot_from_session(row, session))
}

fn snapshot_from_session(
    row: agent_session::Model,
    session: PersistedAgentSession,
) -> SessionSnapshot {
    let active_execution_generation = session
        .execution_state
        .waitable_task()
        .map(|action| action.execution_id.clone());
    let unresolved_action = match session.execution_state.unknown() {
        Some(ExecutionState::OutcomeUnknown { action, .. }) => Some(action.clone()),
        _ => None,
    };
    SessionSnapshot {
        interactive_message_id: desk_diagnose_core::openui::interactive_id(&session),
        steer_target: session.steer_target(),
        steering_members: session
            .steering
            .as_ref()
            .map(|round| round.members.clone())
            .unwrap_or_default(),
        control_revision: session.control_revision,
        main_stopped: session.main_stopped,
        input_reports: Vec::new(),
        subagents: Default::default(),
        decision_pause: session.decision_pause.clone(),
        file_scope: session.file_scope,
        terminal_error: session.terminal_error,
        temporary_conversation: session.agent_data.as_ref().map(|data| data.temporary),

        context_usage: session
            .context_usage_basis
            .as_ref()
            .and_then(|basis| {
                basis.usage_with_archive_offset(
                    &session.conversation,
                    session.archived_message_count as usize,
                )
            })
            .map(|mut usage| {
                usage.latest_model_call = session.latest_model_context.clone();
                usage
            }),
        client_conversation_id: session.client_conversation_id,
        session_generation: 1,
        seq: row.version,
        active: session.turn_state.is_active()
            && row
                .lease_deadline
                .is_some_and(|deadline| deadline > desk_agent_data_store::datetime::utc_now()),
        request_id: session.current_request_id,
        active_execution_generation,
        unresolved_action,
        latest_input_seq: session.latest_input_seq,
        input_revision: session.input_revision,
        handled_input_seq: session.handled_input_seq,
        last_event_seq: session.last_event_seq,
        scope_snapshot: session.scope_snapshot,
        task_status_projection: session.task_status_projection,
        permission_requests: session.permission_requests,
        permission_decisions: session.permission_decisions,
        visual_evidence: session.visual_evidence,
        messages: session
            .conversation
            .into_iter()
            .filter(|message| {
                !desk_diagnose_core::permission_resume::is_resume_control_message(message)
            })
            .collect(),
        context_notices: session.context_notices,
        context_attachments: session.context_attachments,
        device_aliases: session.ui_references.native_to_device_alias_map(),
        owner_uploads: session.owner_uploads,
        device_uploads: session.device_uploads,
    }
}

fn heartbeat_backend(error: DbErr) -> AgentError {
    let retryable = matches!(
        &error,
        DbErr::Conn(_) | DbErr::ConnectionAcquire(_) | DbErr::Exec(_) | DbErr::Query(_)
    );
    AgentError {
        retryable,
        ..internal(format!("session renewal storage error: {error}"))
    }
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

async fn append_cold_chunks_on<C: sea_orm::ConnectionTrait>(
    db: &C,
    session: &PersistedAgentSession,
    chunks: &[desk_diagnose_core::session::ColdArchiveChunk],
) -> Result<(), AgentError> {
    for chunk in chunks {
        desk_agent_data_store::history_chunk::append_chunk_on(
            db,
            desk_agent_data_store::history_chunk::NewHistoryChunk {
                conversation_id: session.conversation_id.clone(),
                actor_id: session.actor_id.clone(),
                chunk_seq: chunk.meta.chunk_seq,
                start_index: chunk.meta.start_index,
                message_count: chunk.meta.message_count,
                first_message_id: chunk.meta.first_message_id.clone(),
                last_message_id: chunk.meta.last_message_id.clone(),
                chunk_json: chunk.chunk_json.clone(),
                created_at_ms: chunk.created_at_ms,
            },
        )
        .await
        .map_err(|e| internal(format!("append cold history chunk: {e}")))?;
    }
    Ok(())
}

fn decode_history_chunk_rows(
    rows: Vec<crate::entity::agent_session_history_chunk::Model>,
) -> Result<Vec<desk_diagnose_core::session::ArchivedHistoryChunk>, AgentError> {
    rows.into_iter()
        .map(|row| {
            let messages = desk_diagnose_core::session::decode_history_chunk(&row.chunk_json)
                .map_err(|e| internal(format!("decode cold history chunk: {e}")))?;
            Ok(desk_diagnose_core::session::ArchivedHistoryChunk {
                chunk_seq: u32::try_from(row.chunk_seq)
                    .map_err(|_| internal("invalid chunk_seq"))?,
                start_index: u32::try_from(row.start_index)
                    .map_err(|_| internal("invalid start_index"))?,
                messages,
            })
        })
        .collect()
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

fn now_from(raw: &str) -> sea_orm::prelude::DateTimeUtc {
    desk_utils::datetime::parse_rfc3339(raw)
        .map(desk_agent_data_store::datetime::to_database)
        .unwrap_or_else(|_| desk_agent_data_store::datetime::utc_now())
}

async fn find(
    db: &impl sea_orm::ConnectionTrait,
    conversation_id: &str,
) -> Result<Option<agent_session::Model>, sea_orm::DbErr> {
    agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(conversation_id))
        .one(db)
        .await
}

/// Find the newest durable execution correlated to any still-unclosed call. The
/// loop persists each completed read-only result before advancing, so at most one
/// of these calls can have an in-flight mutating task; the explicit tool-call id
/// carried into recovery prevents binding its identity to a different call.
async fn find_recovery_task(
    db: &impl sea_orm::ConnectionTrait,
    conversation_id: &str,
    unclosed_tool_call_ids: &[String],
) -> Result<Option<agent_exec_task::Model>, sea_orm::DbErr> {
    if unclosed_tool_call_ids.is_empty() {
        return Ok(None);
    }
    agent_exec_task::Entity::find()
        .filter(agent_exec_task::Column::ConversationId.eq(conversation_id))
        .filter(agent_exec_task::Column::ToolCallId.is_in(unclosed_tool_call_ids.to_vec()))
        .order_by_desc(agent_exec_task::Column::Id)
        .one(db)
        .await
}

/// Close the dangling calls of an interrupted or failed turn from Signal's
/// durable records. A correlated Computer Action or command task keeps a
/// reconcilable unknown outcome, with a result SQLite already holds applied
/// immediately; any other call provably never ran. Settles the turn as failed;
/// the caller persists the session.
async fn recover_dangling_calls(
    db: &DatabaseConnection,
    session: &mut PersistedAgentSession,
    now: &str,
) -> Result<desk_diagnose_core::model_observability::permission::PendingWaitEnds, AgentError> {
    crate::agent_exec_store::close_task_controls_on(db, session)
        .await
        .map_err(|e| internal(format!("close interrupted task tools: {e}")))?;
    let unclosed = session.unclosed_tool_call_ids();
    let pre_wait_ends =
        desk_diagnose_core::model_observability::permission::PendingWaitEnds::collect_for_closed_ids(
            session,
            &unclosed,
        );
    let task = find_recovery_task(db, &session.conversation_id, &unclosed)
        .await
        .map_err(|e| internal(format!("load interrupted agent execution: {e}")))?;
    let (recovered_computer, wait_ends) =
        crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
            .recover_computer_session(session, now)
            .await
            .map_err(|_| internal("recover original Computer Action failed"))?;
    if recovered_computer {
        return Ok(wait_ends);
    }
    let closed_released = session.close_released_unstarted(
        desk_diagnose_core::session::RELEASED_TURN_ENDED,
        desk_diagnose_core::session::RELEASED_TURN_ENDED,
    )?;
    recover_command_on(db, session, task, now).await?;
    let open_after = session.unclosed_tool_call_ids();
    let mut newly_closed = closed_released;
    for call_id in unclosed {
        if !open_after.contains(&call_id) && !newly_closed.contains(&call_id) {
            newly_closed.push(call_id);
        }
    }
    Ok(pre_wait_ends.retain_closed(&newly_closed))
}

async fn recover_command_on(
    db: &impl crate::config::ConfigConnection,
    session: &mut PersistedAgentSession,
    task: Option<agent_exec_task::Model>,
    now: &str,
) -> Result<(), AgentError> {
    match task {
        // A background command still in flight keeps its task id as a
        // running service; only its durable state can make it unknown.
        Some(task)
            if crate::agent_exec_store::run_mode(&task).is_background()
                && matches!(
                    task.status.as_str(),
                    crate::agent_exec_store::STATUS_DISPATCHING
                        | crate::agent_exec_store::STATUS_RUNNING
                ) =>
        {
            session.recover_session(
                RecoveryVerdict::BackgroundRunning {
                    run_mode: crate::agent_exec_store::run_mode(&task),
                    tool_call_id: task.tool_call_id.clone(),
                    action: ActionIdentity::agent_exec(
                        task.id,
                        task.exec_request_id.clone(),
                        task.execution_generation.clone(),
                    ),
                },
                now,
            );
        }
        Some(task) => {
            session.recover_session(
                RecoveryVerdict::OutcomeUnknown {
                    tool_call_id: task.tool_call_id.clone(),
                    action: ActionIdentity::agent_exec(
                        task.id,
                        task.exec_request_id.clone(),
                        task.execution_generation.clone(),
                    ),
                },
                now,
            );
            // The terminal keeps its original receipt, so the publisher later
            // recognizes it as delivered.
            if let Some((output, receipt)) =
                crate::agent_exec_store::SignalAgentExecStore::command_result_on(db, &task).await?
            {
                session.apply_completion_with_envelope(
                    &task.event_id,
                    &task.execution_generation,
                    &task.tool_call_id,
                    &task.exec_request_id,
                    &output.content,
                    Some(receipt.envelope),
                    output.format,
                    output.delivery(crate::agent_exec_store::command_failed(&task)),
                    now,
                );
            }
        }
        // No durable task means no mutating command was dispatched: a read-only
        // tool, or a call that failed before dispatch, never ran.
        None => session.recover_session(RecoveryVerdict::NotExecuted, now),
    }
    Ok(())
}

impl SignalAgentSessionStore {
    /// Save one permission request, or every request of one approval group,
    /// with its events in one transaction. In a group save a request that
    /// fails its own authority or validation check fails the whole save with
    /// `PERMISSION_GROUP_MEMBER_REJECTED`; every other failure is internal.
    async fn save_permission_requests(
        &self,
        session: &mut PersistedAgentSession,
        updates: &[PermissionRequestedEvent],
        group: bool,
    ) -> Result<(), AgentError> {
        let last = updates
            .last()
            .ok_or_else(|| internal("permission save has no request"))?;
        if last.event.event_seq != session.last_event_seq
            || updates
                .windows(2)
                .any(|pair| pair[0].event.event_seq.checked_add(1) != Some(pair[1].event.event_seq))
        {
            return Err(internal("permission event does not match session state"));
        }
        let rejected = |update: &PermissionRequestedEvent, error: AgentError| {
            if group {
                desk_diagnose_core::dynamic_run::group_member_rejected(&update.request.request_id)
            } else {
                error
            }
        };
        for update in updates {
            update
                .validate()
                .map_err(|error| internal(format!("invalid permission event: {error}")))?;
            if update.event.run_id != session.conversation_id
                || update.event.input_revision != session.input_revision
                || update.request.state
                    != desk_diagnose_core::dynamic_run::PermissionRequestState::Pending
                || !session
                    .permission_requests
                    .iter()
                    .any(|request| request == &update.request)
            {
                return Err(internal("permission event does not match session state"));
            }
            if !desk_diagnose_core::agent_policy::permits_permission_request(
                session,
                &update.request,
            ) {
                return Err(rejected(
                    update,
                    internal("permission request is outside the conversation authority"),
                ));
            }
        }

        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity)
            .await
            .map_err(|error| internal(format!("begin permission transaction: {error}")))?;
        for update in updates {
            match self
                .validate_permission_member_on(&txn, session, &update.request)
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    txn.rollback().await.ok();
                    return Err(rejected(update, error));
                }
                // A storage failure is never a member rejection: it fails the
                // turn as a single request's save does.
                Err(error) => {
                    txn.rollback().await.ok();
                    return Err(error);
                }
            }
        }
        // The requested inputs and scopes are the requesting output's
        // arguments; an output that was not retained leaves them unproven.
        let input_source = match desk_diagnose_core::model_content::stored::latest_model_output(
            &session.conversation,
        ) {
            Some(output) => {
                crate::schedule_store::ScheduleStore::model_output_source_on(&txn, session, output)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|(_, model_source)| {
                        desk_diagnose_core::model_content::StoredTextSource::model_output(
                            &session.actor_id,
                            model_source,
                            Vec::new(),
                        )
                    })
            }
            None => None,
        };
        let mut proposals = Vec::with_capacity(updates.len());
        for update in updates {
            if let Some(request) = session
                .permission_requests
                .iter_mut()
                .find(|request| request.request_id == update.request.request_id)
            {
                request.input_source = input_source.clone().map(Box::new);
            }
            let mut proposal = update.clone();
            // The stored event matches the session's copy of the request.
            proposal.request.input_source = input_source.clone().map(Box::new);
            proposal.approval_mode_revision = if session.has_direct_approval_origin()
                && session.collaboration_execution_scope().is_none_or(
                    desk_diagnose_core::collaboration_scope::allows_permission_candidates,
                ) {
                crate::agent_approval_store::preference_for_session_on(&txn, session)
                    .await
                    .map_err(|_| internal("unattended command mode is unavailable"))?
                    .and_then(|preference| {
                        preference.unattended_proposal_revision(session, &update.request)
                    })
            } else {
                None
            };
            proposals.push(proposal);
        }
        let now = desk_agent_data_store::datetime::utc_now();
        let old_version = session.version;
        let new_version = old_version + 1;
        desk_diagnose_core::image_input::retain_latest_session_image(&mut session.conversation)
            .map_err(|error| internal(format!("invalid session image: {error}")))?;
        let state_json = session
            .encode_json_for_storage_with_version(new_version)
            .map_err(|error| internal(format!("encode agent session state: {error}")))?;
        let lease_deadline = session.turn_state.is_active().then_some(
            now + desk_agent_data_store::datetime::database_interval(
                jiff::SignedDuration::from_secs(LEASE_TTL_SECS),
            ),
        );
        let projection = AgentSessionProjection::from_session(session);
        let result = apply_projection_to_update(
            agent_session::Entity::update_many()
                .col_expr(agent_session::Column::StateJson, Expr::value(state_json))
                .col_expr(agent_session::Column::Version, Expr::value(new_version))
                .col_expr(
                    agent_session::Column::LeaseDeadline,
                    Expr::value(lease_deadline),
                )
                .col_expr(agent_session::Column::UpdatedAt, Expr::value(now))
                .filter(agent_session::Column::ConversationId.eq(&session.conversation_id))
                .filter(agent_session::Column::Version.eq(old_version))
                .filter(agent_session::Column::LeaseToken.eq(session.lease_token as i64)),
            &projection,
        )
        .exec(&txn)
        .await
        .map_err(|error| internal(format!("save permission session: {error}")))?;
        if result.rows_affected != 1 {
            txn.rollback().await.ok();
            return Err(internal("agent session lease or version was lost"));
        }

        for proposal in &proposals {
            agent_run_event::ActiveModel {
                event_id: Set(proposal.event.event_id.clone()),
                run_id: Set(proposal.event.run_id.clone()),
                event_seq: Set(i64::try_from(proposal.event.event_seq)
                    .map_err(|_| internal("permission event sequence exceeds SQLite range"))?),
                input_revision: Set(i64::try_from(proposal.event.input_revision)
                    .map_err(|_| internal("permission input revision exceeds SQLite range"))?),
                kind: Set(proposal.event.kind.as_str().into()),
                correlation_id: Set(proposal.event.correlation_id.clone()),
                input_seq: Set(None),
                actor_id: Set(Some(session.actor_id.clone())),
                source_envelope_ids_json: Set(serde_json::to_string(
                    &proposal.event.source_envelope_ids,
                )
                .map_err(|error| {
                    internal(format!("encode permission source envelopes: {error}"))
                })?),
                result_envelope_ids_json: Set(serde_json::to_string(
                    &proposal.event.result_envelope_ids,
                )
                .map_err(|error| {
                    internal(format!("encode permission result envelopes: {error}"))
                })?),
                payload_json: Set(serde_json::to_string(proposal)
                    .map_err(|error| internal(format!("encode permission event: {error}")))?),
                payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
                created_at: Set(now_from(&proposal.event.created_at)),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(|error| internal(format!("append permission event: {error}")))?;
        }
        // A selected read can pause before the first model dispatch. Commit
        // its steering claim together with the authoritative permission card.
        use desk_agent_data_store::main_request::steering;
        let preparing = steering::stream::preparing();
        if preparing {
            desk_diagnose_core::future::send_phase(|| {
                steering::release_on(&txn, Some(session.lease_token))
            })
            .await
            .map_err(|error| error.into_agent_error())?;
        }
        if let Some(identity) = session.agent_role.subagent() {
            desk_agent_data_store::agent_view_clock::bump_on(&txn, &identity.root_conversation_id)
                .await
                .map_err(|error| internal(format!("bump root view clock: {error}")))?;
        }
        txn.commit()
            .await
            .map_err(|error| internal(format!("commit permission transaction: {error}")))?;
        if preparing {
            steering::stream::started();
        }
        session.version = new_version;
        if (session.is_collaboration_root() || session.desktop.is_some())
            && let Some(connections) = &self.immediate_no_review_connections
        {
            for proposal in &proposals {
                if proposal.approval_mode_revision.is_some() {
                    let db = self.db.clone();
                    let connections = connections.clone();
                    let subject = crate::agent_approval_store::PendingPermissionReview {
                        conversation_id: session.conversation_id.clone(),
                        owner_id: session.actor_id.clone(),
                        device_id: session.device_id.clone(),
                        target_device_id:
                            desk_diagnose_core::permission_grant::permission_device_id(
                                session,
                                &proposal.request,
                            )
                            .to_string(),
                        request_id: proposal.request.request_id.clone(),
                        kind: desk_diagnose_core::approval_review::PendingRequestKind::Permission,
                    };
                    actix_web::rt::spawn(async move {
                        let _ = crate::approval_dispatch::trigger_immediate_no_review_and_resume(
                            db,
                            connections,
                            subject,
                        )
                        .await;
                    });
                }
            }
        }
        Ok(())
    }

    /// The per-request checks of a permission save: the target device, the
    /// subscription work, a child's delegated source and the task authority.
    /// The inner error is the request's rejection; the outer one a storage
    /// failure.
    async fn validate_permission_member_on(
        &self,
        txn: &crate::config::connection::DatabaseTransaction,
        session: &PersistedAgentSession,
        request: &desk_diagnose_core::dynamic_run::PermissionRequest,
    ) -> Result<Result<(), AgentError>, AgentError> {
        if !permission_resume::permission_device_current_on(txn, session, request).await? {
            return Ok(Err(internal("permission target device is unavailable")));
        }
        if !permission_resume::permission_work_current(txn, session, request).await? {
            return Ok(Err(internal("subscription work is unavailable")));
        }
        if !session.agent_role.is_main() {
            let current = crate::agent_subagent_store::check_child_action_on(txn, session).await;
            if !current.map_err(|_| internal("delegated planning source is unavailable"))? {
                return Ok(Err(internal(
                    "delegated planning source is paused or no longer current",
                )));
            }
        }
        match crate::schedule_store::validate_task_permission_on(txn, session, request).await {
            Ok(()) => Ok(Ok(())),
            Err(crate::schedule_store::ScheduleStoreError::Backend(_)) => {
                Err(internal("task permission authority is unavailable"))
            }
            Err(_) => Ok(Err(internal(
                "permission request exceeds current task authority",
            ))),
        }
    }
}

pub(crate) async fn insert_task_status_event_on<C: sea_orm::ConnectionTrait>(
    txn: &C,
    session: &PersistedAgentSession,
    update: &TaskStatusUpdatedEvent,
) -> Result<(), AgentError> {
    update
        .validate()
        .map_err(|error| internal(format!("invalid task-status event: {error}")))?;
    if update.event.run_id != session.conversation_id
        || update.event.event_seq != session.last_event_seq
        || update.event.input_revision != session.input_revision
        || !session
            .task_status_projection
            .as_ref()
            .is_some_and(|p| p.revision == update.revision && p.items.len() == update.item_count)
    {
        return Err(internal("task-status event does not match session state"));
    }
    let event_seq = i64::try_from(update.event.event_seq)
        .map_err(|_| internal("task-status event sequence exceeds SQLite range"))?;
    let input_revision = i64::try_from(update.event.input_revision)
        .map_err(|_| internal("task-status input revision exceeds SQLite range"))?;
    let payload_json = serde_json::to_string(update)
        .map_err(|error| internal(format!("encode task-status event: {error}")))?;
    agent_run_event::ActiveModel {
        event_id: Set(update.event.event_id.clone()),
        run_id: Set(update.event.run_id.clone()),
        event_seq: Set(event_seq),
        input_revision: Set(input_revision),
        kind: Set(update.event.kind.as_str().into()),
        correlation_id: Set(update.event.correlation_id.clone()),
        input_seq: Set(None),
        actor_id: Set(Some(session.actor_id.clone())),
        source_envelope_ids_json: Set(serde_json::to_string(&update.event.source_envelope_ids)
            .map_err(|error| internal(format!("encode task-status source envelopes: {error}")))?),
        result_envelope_ids_json: Set(serde_json::to_string(&update.event.result_envelope_ids)
            .map_err(|error| internal(format!("encode task-status result envelopes: {error}")))?),
        payload_json: Set(payload_json),
        payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
        created_at: Set(now_from(&update.event.created_at)),
        ..Default::default()
    }
    .insert(txn)
    .await
    .map_err(|error| internal(format!("append task-status event: {error}")))?;
    Ok(())
}

impl SignalAgentSessionStore {
    async fn save_response_with_event(
        &self,
        session: &mut PersistedAgentSession,
        seen: &[desk_diagnose_core::subagent::seen::SeenTask],
        task_status_event: Option<&TaskStatusUpdatedEvent>,
    ) -> Result<(), AgentError> {
        let started = std::time::Instant::now();
        let result = desk_diagnose_core::future::boxed(|| async {
            if !session.agent_role.is_main() {
                return crate::agent_subagent_store::save_child_session_with_event(
                    &self.db,
                    session,
                    task_status_event,
                )
                .await
                .map_err(|error| internal(format!("save delegated session: {error}")));
            }
            if session.delegation_group_id.is_some() {
                return desk_diagnose_core::future::send_phase(|| {
                    crate::agent_subagent_store::save_main_delegation_session_with_event(
                        &self.db,
                        session,
                        seen,
                        task_status_event,
                    )
                })
                .await
                .map_err(|error| internal(format!("save delegation source session: {error}")));
            }
            let now = desk_agent_data_store::datetime::utc_now();
            let now_ms = now.timestamp_millis();
            let new_version = session.version + 1;
            desk_diagnose_core::image_input::retain_latest_session_image(&mut session.conversation)
                .map_err(|error| internal(format!("invalid session image: {error}")))?;
            let mut staged: Option<Box<PersistedAgentSession>> = None;
            let mut pending_chunks: Vec<desk_diagnose_core::session::ColdArchiveChunk> = Vec::new();
            if session.safe_cold_archive_watermark()
                >= desk_diagnose_core::session::COLD_CHUNK_TARGET_MESSAGES
            {
                let mut candidate = session.clone_boxed();
                while let Some(chunk) = candidate
                    .take_cold_archive_chunk(now_ms)
                    .map_err(|e| internal(format!("archive agent session chunk: {e}")))?
                {
                    pending_chunks.push(chunk);
                }
                if !pending_chunks.is_empty() {
                    staged = Some(candidate);
                }
            }
            let effective: &PersistedAgentSession = staged.as_deref().unwrap_or(session);
            // Pixels persist separately as attachments. Keep the latest validated
            // image in the live turn for the next model step, but save only the
            // text projection and attachment references in session JSON.
            let state_json = effective
                .encode_json_for_storage_with_version(new_version)
                .map_err(|e| internal(format!("encode agent session state: {e}")))?;
            let lease_deadline = effective.turn_state.is_active().then_some(
                now + desk_agent_data_store::datetime::database_interval(
                    jiff::SignedDuration::from_secs(LEASE_TTL_SECS),
                ),
            );
            let result = if effective.surface == AgentSessionSurface::AiAgent
                && effective.agent_data.is_some()
            {
                desk_diagnose_core::future::boxed(|| {
                    history_save::with_history(
                        &self.db,
                        effective,
                        &state_json,
                        new_version,
                        now,
                        lease_deadline,
                        task_status_event,
                        &pending_chunks,
                    )
                })
                .await?
            } else if effective.owner_question.as_ref().is_some_and(|w| w.open)
                || task_status_event.is_some()
                || !pending_chunks.is_empty()
                || effective.agent_role.subagent().is_some()
            {
                let txn = crate::db::begin_write(&self.db, agent_session::Entity)
                    .await
                    .map_err(|error| internal(format!("open session transaction: {error}")))?;
                let update = history_save::persist_on(
                    &txn,
                    effective,
                    &state_json,
                    new_version,
                    now,
                    lease_deadline,
                    None,
                )
                .await
                .map_err(|e| internal(format!("save agent session: {e}")))?;
                if update.rows_affected != 1 {
                    txn.rollback().await.ok();
                    return Err(internal("agent session lease or version was lost"));
                }
                if !pending_chunks.is_empty() {
                    desk_diagnose_core::future::boxed(|| {
                        append_cold_chunks_on(&txn, effective, &pending_chunks)
                    })
                    .await?;
                }
                if let Some(event) = task_status_event {
                    insert_task_status_event_on(&txn, effective, event).await?;
                }
                if let Some(identity) = effective.agent_role.subagent() {
                    desk_agent_data_store::agent_view_clock::bump_on(
                        &txn,
                        &identity.root_conversation_id,
                    )
                    .await
                    .map_err(|e| internal(format!("bump root view clock: {e}")))?;
                }
                txn.commit()
                    .await
                    .map_err(|e| internal(format!("commit agent session: {e}")))?;
                update
            } else {
                history_save::persist_on(
                    &self.db,
                    effective,
                    &state_json,
                    new_version,
                    now,
                    lease_deadline,
                    None,
                )
                .await
                .map_err(|e| internal(format!("save agent session: {e}")))?
            };
            if result.rows_affected != 1 {
                return Err(internal("agent session lease or version was lost"));
            }
            if let Some(archived) = staged {
                *session = *archived;
            }
            session.version = new_version;
            Ok(())
        })
        .await;
        log::info!(
            "[turn-timing] saved session: conversation={}, version={}, elapsed_ms={}",
            session.conversation_id,
            session.version,
            started.elapsed().as_millis()
        );
        result
    }
}

#[async_trait(?Send)]
impl SessionSeam for SignalAgentSessionStore {
    async fn recover_failed_turn(
        &self,
        session: &mut PersistedAgentSession,
        now: &str,
    ) -> Result<(), AgentError> {
        recover_dangling_calls(&self.db, session, now)
            .await
            .map(|_| ())
    }

    async fn application_scope_default_uses(&self) -> u32 {
        use crate::config::ConfigConnection;
        self.db
            .config_read()
            .await
            .ai_gateway
            .application_scope_default_uses
    }

    async fn session_no_review_active(&self, session: &PersistedAgentSession) -> bool {
        if !session.has_direct_approval_origin() {
            return false;
        }
        let Some(connections) = &self.immediate_no_review_connections else {
            return false;
        };
        let is_no_review =
            crate::agent_approval_store::preference_for_session_on(&self.db, session)
                .await
                .ok()
                .flatten()
                .is_some_and(|pref| {
                    pref.mode
                        == desk_agent_protocol::ai_agent::approval_mode::AgentApprovalMode::NoReview
                });
        if !is_no_review {
            return false;
        }
        let target_device_id = if !session.device_id.is_empty() {
            Some(session.device_id.as_str())
        } else {
            session
                .agent_request_targets()
                .and_then(|targets| (targets.len() == 1).then_some(targets[0].device_id.as_str()))
        };
        let Some(device_id) = target_device_id else {
            return false;
        };
        let connection_id = {
            let map = connections.read().await;
            let mut targets = map.values().filter(|target| {
                target.auth_context.auth_kind
                    == desk_signal_facade::model::auth_context::AuthKind::TokenAuth
                    && target.auth_context.remote_desk_type
                        == desk_signal_facade::model::signal::RemoteDeskTypeEnum::Server
                    && target.client_id.as_deref() == Some(device_id)
            });
            let first = targets
                .next()
                .map(|target| target.model.connection_id.clone());
            if targets.next().is_some() {
                None
            } else {
                first
            }
        };
        let Some(connection_id) = connection_id else {
            return false;
        };
        crate::computer_use_readiness::global_computer_use_readiness_cache()
            .get_fresh(&connection_id, jiff::Timestamp::now())
            .is_some_and(|ready| ready.readiness.unattended_desktop_actions)
    }

    async fn conversation_title_limit(
        &self,
        session: &PersistedAgentSession,
    ) -> Result<Option<usize>, AgentError> {
        self.load_title_limit(session).await
    }

    async fn save_conversation_title(
        &self,
        session: &PersistedAgentSession,
        title: &str,
    ) -> Result<(), AgentError> {
        self.store_title(session, title).await
    }

    fn memory(&self) -> Option<&dyn desk_diagnose_core::ai_agent::seam::MemorySeam> {
        (self.surface == AgentSessionSurface::AiAgent)
            .then_some(self as &dyn desk_diagnose_core::ai_agent::seam::MemorySeam)
    }

    fn memory_mutation(
        &self,
    ) -> Option<&dyn desk_diagnose_core::ai_agent::seam::MemoryMutationSeam> {
        self.memory()
            .map(|_| self as &dyn desk_diagnose_core::ai_agent::seam::MemoryMutationSeam)
    }

    fn conversation_search(
        &self,
    ) -> Option<&dyn desk_diagnose_core::ai_agent::seam::ConversationSearchSeam> {
        (self.surface == AgentSessionSurface::AiAgent)
            .then_some(self as &dyn desk_diagnose_core::ai_agent::seam::ConversationSearchSeam)
    }

    async fn agent_data_request_manifest(
        &self,
        session: &PersistedAgentSession,
        request: &desk_diagnose_core::seam::ModelRequest,
        now_unix_ms: u64,
    ) -> Result<Option<desk_diagnose_core::ai_agent::seam::AgentModelDataManifest>, AgentError>
    {
        crate::agent_data_store::prepare_request_manifest(&self.db, session, request, now_unix_ms)
            .await
            .map_err(crate::agent_data_store::AgentStoreError::into_agent_error)
    }

    async fn skill_catalog(
        &self,
        session: &PersistedAgentSession,
        request: &desk_diagnose_core::skills::SkillCatalogRequest,
    ) -> Result<desk_diagnose_core::skills::SkillCatalog, AgentError> {
        crate::agent_skills::catalog(&self.db, &session.actor_id, request)
            .await
            .map_err(|_| AgentError {
                kind: desk_agent_protocol::AgentErrorKind::Internal,
                message: "Skill catalog is unavailable".into(),
                retryable: true,
                safe_for_model: false,
                error_code: None,
            })
    }

    async fn agent_data_access(
        &self,
        session: &PersistedAgentSession,
        now_unix_ms: u64,
    ) -> Result<Option<desk_diagnose_core::ai_agent::data_access::AgentDataToolAccess>, AgentError>
    {
        crate::agent_data_store::context_access(&self.db, session, now_unix_ms)
            .await
            .map_err(crate::agent_data_store::AgentStoreError::into_agent_error)
    }

    fn subagents(
        &self,
        session: &PersistedAgentSession,
    ) -> Option<&dyn desk_diagnose_core::subagent::seam::SubAgentSeam> {
        (session.agent_role.subagent().is_some() || session.delegation_group_id.is_some())
            .then_some(self as &dyn desk_diagnose_core::subagent::seam::SubAgentSeam)
    }

    async fn reserve_delegation_call(
        &self,
        session: &PersistedAgentSession,
        logical_id: &str,
        kind: desk_diagnose_core::subagent::reservation::DelegationCallKind,
        arguments_sha256: &str,
        upper: desk_diagnose_core::goal::GoalUsage,
        now: &str,
    ) -> Result<desk_diagnose_core::subagent::reservation::CallAdmission, AgentError> {
        let now = desk_utils::datetime::parse_rfc3339(now)
            .map(desk_agent_data_store::datetime::to_database)
            .map_err(|_| internal("invalid delegation budget clock"))?;
        crate::agent_subagent_store::SubAgentStore::new(self.db.clone())
            .reserve_runtime_call(
                session,
                logical_id,
                kind,
                arguments_sha256,
                upper,
                now.timestamp_millis(),
            )
            .await
            .map_err(|error| internal(format!("delegation call accounting: {error}")))
    }

    async fn settle_delegation_call(
        &self,
        reservation: &desk_diagnose_core::subagent::reservation::DelegationCallReservation,
        settlement: desk_diagnose_core::seam::DelegationCallSettlement,
        now: &str,
    ) -> Result<(), AgentError> {
        let now = desk_utils::datetime::parse_rfc3339(now)
            .map(desk_agent_data_store::datetime::to_database)
            .map_err(|_| internal("invalid delegation settlement clock"))?;
        crate::agent_subagent_store::SubAgentStore::new(self.db.clone())
            .settle_runtime_call(reservation, settlement, now.timestamp_millis())
            .await
            .map_err(|error| internal(format!("delegation call accounting: {error}")))
    }

    async fn delete_attachments(
        &self,
        session: &PersistedAgentSession,
        ids: &[String],
    ) -> Result<(), AgentError> {
        crate::agent_attachment_store::delete(
            &self.db,
            &session.conversation_id,
            &session.actor_id,
            ids,
        )
        .await
        .map_err(|e| internal(format!("Attachment deletion failed: {e}")))
    }
    async fn attachment_usage(&self, session: &PersistedAgentSession) -> Result<u64, AgentError> {
        crate::agent_attachment_store::usage(&self.db, &session.conversation_id, &session.actor_id)
            .await
            .map_err(|e| internal(format!("Attachment usage failed: {e}")))
    }

    async fn unavailable_attachment_ids(
        &self,
        session: &PersistedAgentSession,
        attachment_ids: &[String],
    ) -> Result<std::collections::BTreeSet<String>, AgentError> {
        crate::agent_attachment_store::unavailable_attachment_ids(&self.db, session, attachment_ids)
            .await
            .map_err(|e| internal(format!("Attachment availability check failed: {e}")))
    }

    async fn store_attachment_batch(
        &self,
        session: &PersistedAgentSession,
        attachments: &[desk_diagnose_core::conversation_attachment::batch::PreparedAttachment],
    ) -> Result<Vec<desk_diagnose_core::conversation_attachment::AttachmentMetadata>, AgentError>
    {
        crate::agent_attachment_store::store_batch(&self.db, session, attachments)
            .await
            .map_err(|e| match e {
                sea_orm::DbErr::Custom(message)
                    if message == desk_diagnose_core::conversation_attachment::batch::ATTACHMENT_QUOTA_ERROR =>
                {
                    AgentError {
                        kind: AgentErrorKind::AttachmentCapacity,
                        message,
                        retryable: false,
                        safe_for_model: true,
                        error_code: None,
                    }
                }
                other => internal(format!("Attachment storage failed: {other}")),
            })
    }
    async fn list_attachments(
        &self,
        session: &PersistedAgentSession,
        before: Option<&str>,
    ) -> Result<Vec<desk_diagnose_core::conversation_attachment::AttachmentMetadata>, AgentError>
    {
        crate::agent_attachment_store::list(
            &self.db,
            &session.conversation_id,
            &session.actor_id,
            before,
        )
        .await
        .map_err(|e| internal(format!("Attachment listing failed: {e}")))
    }
    async fn read_attachment(
        &self,
        session: &PersistedAgentSession,
        attachment_id: &str,
        consume: bool,
    ) -> Result<desk_diagnose_core::conversation_attachment::batch::PreparedAttachment, AgentError>
    {
        crate::agent_attachment_store::read(
            &self.db,
            &session.conversation_id,
            &session.actor_id,
            attachment_id,
            consume,
        )
        .await
        .map_err(|e| match &e {
            sea_orm::DbErr::Custom(reason)
                if reason == "Attachment was deleted"
                    || reason.starts_with(
                        "Attachment was automatically evicted by the conversation storage quota;",
                    ) =>
            {
                desk_diagnose_core::conversation_attachment::invalid(reason)
            }
            _ => internal("Attachment reading failed"),
        })
    }

    async fn store_image(
        &self,
        session: &PersistedAgentSession,
        attachment: &desk_diagnose_core::conversation_image::ImageAttachment,
        pixels: &[u8],
    ) -> Result<bool, AgentError> {
        crate::agent_image_store::store(&self.db, session, attachment, pixels)
            .await
            .map_err(|e| match e {
                sea_orm::DbErr::Custom(message)
                    if message == desk_diagnose_core::conversation_attachment::batch::ATTACHMENT_QUOTA_ERROR =>
                {
                    AgentError {
                        kind: AgentErrorKind::AttachmentCapacity,
                        message,
                        retryable: false,
                        safe_for_model: true,
                        error_code: None,
                    }
                }
                other => internal(format!("Screenshot storage failed: {other}")),
            })?;
        Ok(true)
    }
    async fn list_images(
        &self,
        session: &PersistedAgentSession,
        before: Option<&str>,
    ) -> Result<Vec<desk_diagnose_core::conversation_image::ImageAttachment>, AgentError> {
        crate::agent_image_store::list_records(
            &self.db,
            &session.conversation_id,
            &session.actor_id,
            before,
        )
        .await
        .map_err(|_| {
            desk_diagnose_core::conversation_image::error("Stored screenshot index is unavailable")
        })
    }
    async fn read_image(
        &self,
        session: &PersistedAgentSession,
        tool_call_id: Option<&str>,
        attachment_id: Option<&str>,
    ) -> Result<desk_diagnose_core::chat::ChatMessage, AgentError> {
        let (attachment, pixels) = crate::agent_image_store::read(
            &self.db,
            &session.conversation_id,
            &session.actor_id,
            attachment_id,
            tool_call_id,
        )
        .await
        .map_err(|_| {
            desk_diagnose_core::conversation_image::error("Stored screenshot is unavailable")
        })?;
        attachment.restore(&pixels)
    }

    async fn permission_request_can_renew(
        &self,
        session: &PersistedAgentSession,
        request: &desk_diagnose_core::dynamic_run::PermissionRequest,
    ) -> Result<bool, AgentError> {
        let grants =
            crate::capability_grant_store::SignalCapabilityGrantStore::new(self.db.clone())
                .list_for_subject(
                    &session.conversation_id,
                    &session.actor_id,
                    permission_device_id(session, request),
                )
                .await
                .map_err(|_| AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::Internal,
                    message: "Could not read current permission grants".into(),
                    retryable: true,
                    safe_for_model: true,
                    error_code: None,
                })?;
        Ok(
            desk_diagnose_core::permission_grant::permission_request_can_renew(
                session,
                request,
                &grants,
                jiff::Timestamp::now().as_millisecond().max(0) as u64,
            ),
        )
    }

    async fn manage_schedule_tool(
        &self,
        session: &mut PersistedAgentSession,
        call: &desk_diagnose_core::chat::ToolCall,
        observation: desk_diagnose_core::model_observability::tool::ToolObservation,
    ) -> Result<String, AgentError> {
        crate::schedule_store::ScheduleStore::new(self.db.clone())
            .manage_from_session(session, call, &observation)
            .await
            .map_err(|error| match error {
                crate::schedule_store::ScheduleStoreError::ToolInput(message) => {
                    desk_diagnose_core::schedule::proposal::invalid_input(message)
                }
                crate::schedule_store::ScheduleStoreError::CredentialInPrompt => {
                    desk_diagnose_core::schedule::proposal::invalid_input(
                        desk_agent_data_store::schedule::CREDENTIAL_IN_PROMPT,
                    )
                }
                crate::schedule_store::ScheduleStoreError::ExceedsSessionRetention {
                    max_delay_seconds,
                } => desk_diagnose_core::schedule::proposal::exceeds_session_retention(
                    max_delay_seconds,
                ),
                _ => desk_diagnose_core::schedule::proposal::unavailable(),
            })
    }

    async fn skill_propose(
        &self,
        session: &mut PersistedAgentSession,
        call: &desk_diagnose_core::chat::ToolCall,
        observation: desk_diagnose_core::model_observability::tool::ToolObservation,
    ) -> Result<String, AgentError> {
        crate::agent_skills::propose(&self.db, session, call, &observation).await
    }

    async fn claim_turn(
        &self,
        params: ClaimTurnParams,
    ) -> Result<PersistedAgentSession, ClaimError> {
        if matches!(
            params.trigger_origin,
            desk_diagnose_core::session::TriggerOrigin::ScheduledContinuation
                | desk_diagnose_core::session::TriggerOrigin::GoalContinuation
                | desk_diagnose_core::session::TriggerOrigin::SubAgentMailbox
                | desk_diagnose_core::session::TriggerOrigin::SubAgentCompletion
        ) {
            return Err(ClaimError::Backend(internal(
                "continuation requires its atomic source and session claim",
            )));
        }
        if params.trigger_origin == desk_diagnose_core::session::TriggerOrigin::PermissionDecision {
            return desk_diagnose_core::future::phase(|| self.claim_permission_resume(params))
                .await;
        }
        if self.permission_resume.is_some()
            || (params.trigger_origin
                == desk_diagnose_core::session::TriggerOrigin::ProposalDecision)
                != self.decision_resume.is_some()
        {
            return Err(ClaimError::Backend(internal(
                "permission resume trigger mismatch",
            )));
        }
        let now = now_from(&params.now);
        for _ in 0..CLAIM_ATTEMPTS {
            let claimed = match find(&self.db, &params.conversation_id)
                .await
                .map_err(|e| ClaimError::Backend(internal(format!("load agent session: {e}"))))?
            {
                Some(row) => {
                    desk_diagnose_core::future::phase(|| self.claim_existing(row, &params, now))
                        .await?
                }
                None => desk_diagnose_core::future::phase(|| self.claim_new(&params, now)).await?,
            };
            if let Some(session) = claimed {
                return Ok(*session);
            }
        }
        Err(ClaimError::Busy)
    }

    async fn owner_question_timeout_ms(&self) -> Result<u64, AgentError> {
        crate::goal_budget_policy::read(&self.db)
            .await
            .map(|p| p.owner_question_timeout_ms)
            .map_err(|_| internal("goal question timeout policy is unavailable"))
    }

    async fn load_history_chunks(
        &self,
        conversation_id: &str,
        chunk_seqs: &[u32],
    ) -> Result<Vec<desk_diagnose_core::session::ArchivedHistoryChunk>, AgentError> {
        let rows = desk_diagnose_core::future::boxed(|| {
            desk_agent_data_store::history_chunk::load_chunks_by_seq_on(
                &self.db,
                conversation_id,
                chunk_seqs,
            )
        })
        .await
        .map_err(|e| internal(format!("load cold history chunks: {e}")))?;
        decode_history_chunk_rows(rows)
    }

    async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
        self.save_response(session, &[]).await
    }

    async fn save_response(
        &self,
        session: &mut PersistedAgentSession,
        seen: &[desk_diagnose_core::subagent::seen::SeenTask],
    ) -> Result<(), AgentError> {
        self.save_response_with_event(session, seen, None).await
    }

    async fn settle_goal_slice(
        &self,
        session: &mut PersistedAgentSession,
        end: &desk_diagnose_core::goal::GoalSegmentEnd,
        result_fingerprints: &[String],
        now: &str,
    ) -> Result<(), AgentError> {
        let now = desk_utils::datetime::parse_rfc3339(now)
            .map(desk_agent_data_store::datetime::to_database)
            .map_err(|_| internal("invalid goal settlement clock"))?;
        crate::agent_goal_store::settle_slice(&self.db, session, end, result_fingerprints, now)
            .await
            .map_err(|error| internal(format!("settle AI Agent goal: {error}")))?;
        Ok(())
    }

    async fn prepare_goal_work_wait(
        &self,
        session: &PersistedAgentSession,
        call_id: &str,
    ) -> Result<Option<desk_diagnose_core::goal_continuation::GoalWorkWait>, AgentError> {
        let goal = crate::agent_goal_store::load_claimed(&self.db, session)
            .await
            .map_err(|error| internal(format!("prepare goal work wait: {error}")))?;
        crate::goal_work::prepare_on(&self.db, &goal, session, call_id)
            .await
            .map_err(|error| internal(format!("prepare goal work wait: {error}")))
    }

    async fn load_claimed_goal(
        &self,
        session: &PersistedAgentSession,
    ) -> Result<desk_diagnose_core::goal::GoalRun, AgentError> {
        crate::agent_goal_store::load_claimed(&self.db, session)
            .await
            .map_err(|error| internal(format!("load claimed AI Agent goal: {error}")))
    }

    async fn load_scheduled_run(
        &self,
        session: &PersistedAgentSession,
    ) -> Result<desk_diagnose_core::schedule::run_context::ScheduledRunContext, AgentError> {
        desk_agent_data_store::schedule::scheduled_run_on(&self.db, session)
            .await
            .map_err(|error| internal(format!("load scheduled run context: {error:?}")))
    }

    async fn load_goal_for_planning(
        &self,
        session: &PersistedAgentSession,
    ) -> Result<Option<desk_diagnose_core::goal::GoalRun>, AgentError> {
        crate::agent_goal_store::load_for_subject(
            &self.db,
            &session.conversation_id,
            &session.actor_id,
            &session.device_id,
        )
        .await
        .map_err(|error| internal(format!("load AI Agent goal: {error}")))
    }

    async fn load_latest_completed_goal(
        &self,
        session: &PersistedAgentSession,
    ) -> Result<Option<desk_diagnose_core::goal::GoalRun>, AgentError> {
        crate::agent_goal_store::load_latest_completed_for_subject(
            &self.db,
            &session.conversation_id,
            &session.actor_id,
            &session.device_id,
        )
        .await
        .map_err(|error| internal(format!("load completed AI Agent goal: {error}")))
    }

    async fn reserve_goal_budget(
        &self,
        session: &PersistedAgentSession,
        identity: &str,
        upper: desk_diagnose_core::goal::GoalUsage,
        now: &str,
    ) -> Result<(), AgentError> {
        let now = desk_utils::datetime::parse_rfc3339(now)
            .map(desk_agent_data_store::datetime::to_database)
            .map_err(|_| internal("invalid goal budget clock"))?;
        crate::agent_goal_store::reserve_budget(&self.db, session, identity, upper, now)
            .await
            .map_err(|error| internal(format!("reserve AI Agent goal budget: {error}")))?;
        Ok(())
    }

    async fn settle_goal_budget(
        &self,
        session: &PersistedAgentSession,
        identity: &str,
        actual: desk_diagnose_core::goal::GoalUsage,
        now: &str,
    ) -> Result<(), AgentError> {
        let now = desk_utils::datetime::parse_rfc3339(now)
            .map(desk_agent_data_store::datetime::to_database)
            .map_err(|_| internal("invalid goal budget clock"))?;
        crate::agent_goal_store::settle_budget(&self.db, session, identity, actual, now)
            .await
            .map_err(|error| internal(format!("settle AI Agent goal budget: {error}")))?;
        Ok(())
    }

    async fn propose_directory(
        &self,
        session: &mut PersistedAgentSession,
        device_id: &str,
        proposal: desk_diagnose_core::file_scope::DirectoryProposal,
        now_unix_ms: u64,
    ) -> Result<(), AgentError> {
        crate::agent_approval_store::validate_directory_capacity(
            &self.db,
            session,
            device_id,
            proposal.clone(),
            now_unix_ms,
        )
        .await?;
        let now = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
            i64::try_from(now_unix_ms).map_err(|_| internal("invalid directory clock"))?,
        )
        .ok_or_else(|| internal("invalid directory clock"))?;
        self.propose_file_scope_for_turn(session, device_id, proposal, now)
            .await
    }

    async fn save_task_status_update(
        &self,
        session: &mut PersistedAgentSession,
        update: &TaskStatusUpdatedEvent,
    ) -> Result<(), AgentError> {
        self.save_response_with_event(session, &[], Some(update))
            .await
    }

    async fn settle_committed_answer(
        &self,
        stale_session: &PersistedAgentSession,
        now: &str,
    ) -> Result<bool, AgentError> {
        let Some(turn_id) = stale_session.current_turn_id.as_deref() else {
            return Ok(false);
        };
        if !stale_session.has_explicit_final_answer_in_turn(turn_id) {
            return Ok(false);
        }
        for _ in 0..8 {
            let txn = crate::db::begin_write(&self.db, agent_session::Entity)
                .await
                .map_err(|error| internal(format!("begin committed-answer txn: {error}")))?;
            let Some(row) = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(&stale_session.conversation_id))
                .one(&txn)
                .await
                .map_err(|error| internal(format!("load committed-answer session: {error}")))?
            else {
                return Ok(false);
            };
            let mut current = PersistedAgentSession::decode_json(&row.state_json)
                .map_err(|error| internal(format!("decode committed-answer session: {error}")))?;
            if current.lease_token != stale_session.lease_token
                || current.current_turn_id != stale_session.current_turn_id
                || !current.turn_state.is_active()
                || !current.has_explicit_final_answer_in_turn(turn_id)
            {
                return Ok(false);
            }
            let protection = current.context_protection_set();
            let _ = desk_diagnose_core::conversation_attachment::model_read::release_session_reads(
                &mut current,
                &protection,
            );
            desk_diagnose_core::image_input::strip_session_images(&mut current.conversation);
            desk_diagnose_core::visual_evidence::strip_previews(&mut current.visual_evidence);
            current.terminal_error = None;
            current.finish_turn(TurnState::Idle, now.to_string());
            let old_version = row.version;
            let new_version = old_version + 1;
            current.version = new_version;
            let state_json = current
                .encode_json_for_storage()
                .map_err(|error| internal(format!("encode committed-answer session: {error}")))?;
            let projection = AgentSessionProjection::from_session(&current);
            let result = apply_projection_to_update(
                agent_session::Entity::update_many()
                    .col_expr(agent_session::Column::StateJson, Expr::value(state_json))
                    .col_expr(agent_session::Column::Version, Expr::value(new_version))
                    .col_expr(
                        agent_session::Column::LeaseDeadline,
                        Expr::value(None::<sea_orm::prelude::DateTimeUtc>),
                    )
                    .col_expr(agent_session::Column::UpdatedAt, Expr::value(now_from(now)))
                    .filter(agent_session::Column::Id.eq(row.id))
                    .filter(agent_session::Column::Version.eq(old_version))
                    .filter(agent_session::Column::LeaseToken.eq(stale_session.lease_token as i64)),
                &projection,
            )
            .exec(&txn)
            .await
            .map_err(|error| internal(format!("save committed-answer session: {error}")))?;
            if result.rows_affected != 1 {
                txn.rollback().await.ok();
                continue;
            }
            txn.commit()
                .await
                .map_err(|error| internal(format!("commit committed-answer txn: {error}")))?;
            return Ok(true);
        }
        Err(transport("committed-answer settle conflicted; retry"))
    }

    async fn validate_task_permission_request(
        &self,
        session: &PersistedAgentSession,
        request: &desk_diagnose_core::dynamic_run::PermissionRequest,
        registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
    ) -> Result<(), AgentError> {
        crate::schedule_store::ScheduleStore::new(self.db.clone()).validate_task_permission_request(session, request).await
            .map_err(|_| AgentError {
                kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                message: "Permission request is outside the current scheduled run or its authority has expired".into(),
                retryable: false, safe_for_model: true, error_code: None,
            })?;
        crate::agent_approval_store::validate_permission_capacity(
            &self.db, session, request, registry,
        )
        .await
    }

    async fn save_goal_open_request(
        &self,
        session: &mut PersistedAgentSession,
        event: &desk_diagnose_core::goal::GoalOpenRequestEvent,
    ) -> Result<(), AgentError> {
        crate::agent_goal_open_store::save_model_request(&self.db, session, event).await
    }

    async fn save_permission_request(
        &self,
        session: &mut PersistedAgentSession,
        update: &PermissionRequestedEvent,
    ) -> Result<(), AgentError> {
        self.save_permission_requests(session, std::slice::from_ref(update), false)
            .await
    }

    fn report_step_result_missing(&self, conversation_id: &str, call_ids: &[String]) {
        log::error!(
            "[ai-agent] closed tool calls left without a result before the model request: conversation={conversation_id} calls={call_ids:?}"
        );
    }

    async fn save_permission_request_group(
        &self,
        session: &mut PersistedAgentSession,
        events: &[PermissionRequestedEvent],
    ) -> Result<(), AgentError> {
        self.save_permission_requests(session, events, true).await
    }

    async fn latest_input_revision(
        &self,
        conversation_id: &str,
    ) -> Result<Option<u64>, AgentError> {
        Ok(self
            .latest_input_state(conversation_id)
            .await?
            .map(|s| s.input_revision))
    }

    async fn project_input_snapshots(
        &self,
        session: &mut PersistedAgentSession,
        now: u64,
    ) -> Result<bool, AgentError> {
        desk_agent_data_store::snapshot_input::reports::project(&self.db, session, now)
            .await
            .map_err(|e| internal(e.to_string()))
    }

    async fn model_input_revision(
        &self,
        expected: &PersistedAgentSession,
    ) -> Result<Option<u64>, AgentError> {
        let Some(current) = self.latest_input_state(&expected.conversation_id).await? else {
            return Ok(None);
        };
        desk_diagnose_core::grant_disclosure::check_file_scope(expected, &current)?;
        Ok(Some(current.input_revision))
    }

    async fn settle_superseded(
        &self,
        stale_session: &PersistedAgentSession,
        now: &str,
    ) -> Result<bool, AgentError> {
        for _ in 0..CLAIM_ATTEMPTS {
            let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity)
                .await
                .map_err(|error| internal(format!("begin superseded transaction: {error}")))?;
            let Some(row) = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(&stale_session.conversation_id))
                .one(&txn)
                .await
                .map_err(|error| internal(format!("load superseded session: {error}")))?
            else {
                txn.rollback().await.ok();
                return Ok(false);
            };
            let mut current = PersistedAgentSession::decode_json(&row.state_json)
                .map_err(|error| internal(format!("decode superseded session: {error}")))?;
            current.version = row.version;
            if current.input_revision <= stale_session.input_revision
                || row.lease_token != stale_session.lease_token as i64
                || !current.turn_state.is_active()
            {
                txn.rollback().await.ok();
                return Ok(false);
            }
            if current.surface != AgentSessionSurface::AiAgent
                || current.current_turn_id != stale_session.current_turn_id
            {
                return Ok(false);
            }

            // New user messages were appended to the authoritative row while the
            // old owner was running. Temporarily remove them so any completed read
            // results can close their agent tool calls before the new input.
            let stale_ids = stale_session
                .conversation
                .iter()
                .map(|message| message.message_id.as_str())
                .collect::<std::collections::BTreeSet<_>>();
            let mut pending_user_messages = Vec::new();
            current.conversation.retain(|message| {
                let pending = message.role == desk_diagnose_core::chat::ChatRole::User
                    && !desk_diagnose_core::permission_resume::is_resume_control_message(message)
                    && !stale_ids.contains(message.message_id.as_str());
                if pending {
                    pending_user_messages.push(message.clone());
                }
                !pending
            });

            let mut pending_wait_ends =
                desk_diagnose_core::model_observability::permission::PendingWaitEnds::default();
            let open = current.unclosed_tool_call_ids();
            let command = desk_diagnose_core::future::boxed(|| {
                find_recovery_task(&txn, &current.conversation_id, &open)
            })
            .await
            .map_err(|e| internal(format!("load command during supersession: {e}")))?;
            if !open.is_empty() {
                let pre_wait_ends =
                    desk_diagnose_core::model_observability::permission::PendingWaitEnds::collect_for_closed_ids(
                        &current,
                        &open,
                    );
                let (computer, computer_wait_ends) = desk_diagnose_core::future::boxed(|| {
                    crate::capability_grant_store::SignalCapabilityGrantStore::recover_computer_session_on(&txn, &mut current, now)
                })
                .await
                .map_err(|e| internal(format!("recover action during supersession: {e}")))?;
                if computer {
                    pending_wait_ends.extend(computer_wait_ends);
                } else {
                    let closed_released = current.close_released_unstarted(
                        desk_diagnose_core::session::RELEASED_TURN_ENDED,
                        desk_diagnose_core::session::RELEASED_TURN_ENDED,
                    )?;
                    if let Some(task) = command {
                        if task.status == crate::agent_exec_store::STATUS_RUNNING {
                            let action = ActionIdentity::agent_exec(
                                task.id,
                                &task.exec_request_id,
                                &task.execution_generation,
                            );
                            current.recover_session(
                                RecoveryVerdict::BackgroundRunning {
                                    run_mode: crate::agent_exec_store::run_mode(&task),
                                    tool_call_id: task.tool_call_id.clone(),
                                    action,
                                },
                                now,
                            );
                        } else {
                            desk_diagnose_core::future::boxed(|| {
                                recover_command_on(&txn, &mut current, Some(task), now)
                            })
                            .await?;
                        }
                    }
                    let open_after = current.unclosed_tool_call_ids();
                    let mut newly_closed = closed_released;
                    for call_id in &open {
                        if !open_after.contains(call_id) && !newly_closed.contains(call_id) {
                            newly_closed.push(call_id.clone());
                        }
                    }
                    pending_wait_ends.extend(pre_wait_ends.retain_closed(&newly_closed));
                }
            }
            let known_call_ids = current
                .unclosed_tool_call_ids()
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>();
            let current_message_ids = current
                .conversation
                .iter()
                .map(|message| message.message_id.as_str())
                .collect::<std::collections::BTreeSet<_>>();
            let mut merged_results = stale_session
                .conversation
                .iter()
                .filter(|message| {
                    message.role == desk_diagnose_core::chat::ChatRole::Tool
                        && !current_message_ids.contains(message.message_id.as_str())
                        && message
                            .tool_call_id
                            .as_deref()
                            .is_some_and(|call_id| known_call_ids.contains(call_id))
                })
                .cloned()
                .collect::<Vec<_>>();
            current.conversation.append(&mut merged_results);

            let open_calls = current.unclosed_tool_call_ids();
            pending_wait_ends.extend(
                desk_diagnose_core::model_observability::permission::PendingWaitEnds::collect_for_closed_ids(
                    &current,
                    &open_calls,
                ),
            );
            for call_id in open_calls {
                let parent = current
                    .conversation
                    .iter()
                    .find(|message| message.tool_calls.iter().any(|call| call.id == call_id))
                    .and_then(|message| message.data_envelope.clone());
                current
                    .conversation
                    .push(superseded_tool_result(&call_id, parent.as_ref())?);
            }
            current.conversation.append(&mut pending_user_messages);
            current.last_event_seq = current
                .last_event_seq
                .checked_add(1)
                .ok_or_else(|| internal("superseded event sequence exhausted"))?;
            current.finish_turn(TurnState::Idle, now.to_string());
            let source_envelope_ids = current
                .conversation
                .iter()
                .filter(|message| {
                    message.role == desk_diagnose_core::chat::ChatRole::User
                        && !desk_diagnose_core::permission_resume::is_resume_control_message(
                            message,
                        )
                        && !stale_ids.contains(message.message_id.as_str())
                })
                .filter_map(|message| {
                    message
                        .data_envelope
                        .as_ref()
                        .map(|envelope| envelope.envelope_id.clone())
                })
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            let superseded = desk_diagnose_core::dynamic_run::AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: stable_event_id(
                    "superseded",
                    &format!(
                        "{}:{}:{}",
                        current.conversation_id, current.last_event_seq, stale_session.lease_token
                    ),
                ),
                run_id: current.conversation_id.clone(),
                event_seq: current.last_event_seq,
                input_revision: current.input_revision,
                kind: desk_diagnose_core::dynamic_run::AgentRunEventKind::Superseded,
                correlation_id: stale_session.current_turn_id.clone(),
                source_envelope_ids,
                result_envelope_ids: Vec::new(),
                created_at: now.to_string(),
            };
            superseded
                .validate()
                .map_err(|error| internal(format!("invalid superseded event: {error}")))?;

            let old_version = row.version;
            let new_version = old_version + 1;
            let stored = current;
            let state_json = stored
                .encode_json_for_storage_with_version(new_version)
                .map_err(|error| internal(format!("encode superseded session: {error}")))?;
            let projection = AgentSessionProjection::from_session(&stored);
            let result = apply_projection_to_update(
                agent_session::Entity::update_many()
                    .col_expr(agent_session::Column::StateJson, Expr::value(state_json))
                    .col_expr(agent_session::Column::Version, Expr::value(new_version))
                    .col_expr(
                        agent_session::Column::LeaseDeadline,
                        Expr::value(None::<sea_orm::prelude::DateTimeUtc>),
                    )
                    .col_expr(agent_session::Column::UpdatedAt, Expr::value(now_from(now)))
                    .filter(agent_session::Column::Id.eq(row.id))
                    .filter(agent_session::Column::Version.eq(old_version))
                    .filter(agent_session::Column::LeaseToken.eq(stale_session.lease_token as i64)),
                &projection,
            )
            .exec(&txn)
            .await
            .map_err(|error| internal(format!("save superseded session: {error}")))?;
            if result.rows_affected != 1 {
                txn.rollback().await.ok();
                continue;
            }
            agent_run_event::ActiveModel {
                event_id: Set(superseded.event_id.clone()),
                run_id: Set(superseded.run_id.clone()),
                event_seq: Set(i64::try_from(superseded.event_seq)
                    .map_err(|_| internal("superseded event sequence exceeds SQLite range"))?),
                input_revision: Set(i64::try_from(superseded.input_revision)
                    .map_err(|_| internal("superseded input revision exceeds SQLite range"))?),
                kind: Set(superseded.kind.as_str().into()),
                correlation_id: Set(superseded.correlation_id.clone()),
                input_seq: Set(None),
                actor_id: Set(Some(stale_session.actor_id.clone())),
                source_envelope_ids_json: Set(serde_json::to_string(
                    &superseded.source_envelope_ids,
                )
                .map_err(|error| {
                    internal(format!("encode superseded source envelopes: {error}"))
                })?),
                result_envelope_ids_json: Set("[]".into()),
                payload_json: Set(serde_json::to_string(&superseded)
                    .map_err(|error| internal(format!("encode superseded event: {error}")))?),
                payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
                created_at: Set(now_from(now)),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(|error| internal(format!("append superseded event: {error}")))?;
            txn.commit()
                .await
                .map_err(|error| internal(format!("commit superseded transaction: {error}")))?;
            if !pending_wait_ends.is_empty() {
                pending_wait_ends.submit(
                    desk_diagnose_core::model_observability::tool::now_ms(),
                    crate::model_metrics::runtime::submit,
                );
            }
            return Ok(true);
        }
        Err(transport("superseded turn conflicted; retry"))
    }

    async fn heartbeat(
        &self,
        conversation_id: &str,
        lease_token: u64,
        now: &str,
    ) -> Result<(), AgentError> {
        match crate::agent_goal_store::heartbeat_goal_if_running(
            &self.db,
            conversation_id,
            lease_token,
            now_from(now),
        )
        .await
        .map_err(heartbeat_backend)?
        {
            Some(true) => return Ok(()),
            Some(false) => return Err(internal("AI Agent goal lease was lost")),
            None => {}
        }
        let deadline = now_from(now)
            + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_secs(
                LEASE_TTL_SECS,
            ));
        let result = agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::LeaseDeadline,
                Expr::value(Some(deadline)),
            )
            .filter(agent_session::Column::ConversationId.eq(conversation_id))
            .filter(agent_session::Column::LeaseToken.eq(lease_token as i64))
            .filter(agent_session::Column::LeaseDeadline.gt(now_from(now)))
            .exec(&self.db)
            .await
            .map_err(heartbeat_backend)?;
        if result.rows_affected != 1 {
            return Err(internal("agent session lease was lost"));
        }
        Ok(())
    }
}

fn stable_event_id(prefix: &str, value: &str) -> String {
    format!("{prefix}-{:x}", Sha256::digest(value.as_bytes()))
}

fn superseded_tool_result(
    call_id: &str,
    parent: Option<&desk_agent_protocol::data_lineage::DataEnvelope>,
) -> Result<desk_diagnose_core::chat::ChatMessage, AgentError> {
    const CONTENT: &str = "not executed: superseded by newer user input";
    let mut message = desk_diagnose_core::chat::ChatMessage::tool_result(
        stable_event_id("superseded-result-message", call_id),
        call_id,
        CONTENT,
    );
    message = message
        .with_content(
            &desk_diagnose_core::model_content::ModelContent::constant(CONTENT),
            desk_diagnose_core::model_content::Labelling {
                issuing: parent,
                call_id,
                source:
                    desk_diagnose_core::model_message_labels::ServerResultSource::SupersedeToolCall,
                request_only: false,
            },
        )
        .map_err(|error| {
            internal(format!(
                "invalid superseded result envelope: {}",
                error.message
            ))
        })?;
    Ok(message)
}

#[cfg(test)]
mod tests;

impl SignalAgentSessionStore {
    async fn latest_input_state(
        &self,
        conversation_id: &str,
    ) -> Result<Option<PersistedAgentSession>, AgentError> {
        let Some(row) = find(&self.db, conversation_id)
            .await
            .map_err(|error| internal(format!("load current input revision: {error}")))?
        else {
            return Ok(None);
        };
        let session = PersistedAgentSession::decode_json(&row.state_json)
            .map_err(|error| internal(format!("decode current input revision: {error}")))?;
        Ok(Some(session))
    }
}
