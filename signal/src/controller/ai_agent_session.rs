//! Browser-facing access to an OSS AI Agent conversation.
//!
//! The browser supplies the same target connection and conversation intent used
//! by the signaling turn. The server resolves the target's authenticated client
//! id and re-derives the subject-namespaced conversation key. Snapshot reads and
//! background stops can also locate an offline target using an explicit original
//! session id; the subsequent store operation still checks the original actor and
//! device. This recovery selector is not authority to execute a new action.

use actix_session::Session;
use actix_web::{HttpResponse, get, post, web};
use desk_agent_protocol::ai_agent::AiAgentAsk;
use desk_diagnose_core::conversation_key::{
    AgentConversationScope, derive_agent_conversation_key, derive_conversation_key,
};
use desk_diagnose_core::{
    ai_agent::{ai_agent_provider_registry, provider_readiness_reports},
    capability_availability::project_capability_availability,
};
use desk_server_user::{model::CurrentUser, service::UserSessionAccessor};
use desk_signal_facade::model::{
    auth_context::AuthKind, connection::SharedConnectionMap, signal::RemoteDeskTypeEnum,
};
use desk_utils::{error::DeskErrorCode, rest::RestResponse};

use crate::agent_session_store::{PermissionGrantIssuanceContext, SignalAgentSessionStore};
use crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
use crate::error::DeskSignalError;

pub const TAG: &str = "AiAgentSession";
mod approval_mode;
pub use approval_mode::{get_ai_agent_approval_mode, update_ai_agent_approval_mode};
mod command_tasks;
#[cfg(test)]
pub(crate) use command_tasks::background_services;
pub use command_tasks::{cancel_ai_agent_command, list_ai_agent_background_services};
mod device_roster;
mod skill_proposals;
pub use skill_proposals::{decide_ai_agent_skill_proposal, list_ai_agent_skill_proposals};
pub(crate) mod issue_subscriptions;
#[cfg(test)]
pub(crate) use device_roster::update_roster;
pub use device_roster::{get_ai_agent_device_roster, update_ai_agent_device_roster};
pub use issue_subscriptions::{
    get_ai_agent_issue_subscription_accounts, list_ai_agent_issue_subscriptions,
    save_ai_agent_issue_subscription, set_ai_agent_issue_subscription_enabled,
};
mod directories;
mod main_requests;
mod questions;
mod secrets;
mod stop;
pub use questions::respond_to_owner_question;
pub use secrets::{delete_ai_agent_secret, list_ai_agent_secrets};
mod subagents;
mod workbenches;
pub use directories::control_ai_agent_directory;
pub use main_requests::{
    cancel_ai_agent_main_request, list_ai_agent_main_requests, resume_ai_agent_main_requests,
    steer_ai_agent_main_request,
};
pub use stop::stop_ai_agent_session;
pub use subagents::{
    cancel_ai_agent_subagent_task, delete_ai_agent_subagent, list_ai_agent_subagent_tasks,
    mark_ai_agent_subagent_read,
};
pub use workbenches::{
    create_ai_agent_workbench, list_ai_agent_workbench_tasks, list_ai_agent_workbenches,
};
pub(crate) mod recovery;
pub use desk_signal_facade::controller::ai_agent_session::*;

#[utoipa::path(
    tag = TAG,
    summary = "List durable AI Agent actions requiring the account owner's attention",
    params(
        ("offset" = Option<usize>, Query, description = "Rows to skip"),
        ("limit" = Option<usize>, Query, description = "Maximum rows, default 30 and capped at 100"),
    ),
    responses((status = 200, body = RestResponse<AiAgentAttentionListDto>)),
)]
#[get("/my/ai-agent-attention")]
pub async fn list_ai_agent_attention(
    session: Session,
    query: web::Query<AiAgentAttentionQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    let owner = session.get_current_user::<CurrentUser>().map_err(|error| {
        DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.to_string())
    })?;
    if owner.is_none() {
        return Ok(not_accessible());
    }
    let now = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
        DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, "invalid system clock")
    })?;
    let items = crate::agent_owner_attention::list_goal_attention(
        crate::db::get_db(),
        &SINGLE_ACCOUNT_USER_ID.to_string(),
        now,
    )
    .await?;
    let offset = query.offset.unwrap_or_default();
    let limit = query.limit.unwrap_or(30).clamp(1, 100);
    let has_more = offset.saturating_add(limit) < items.len();
    let items = items.into_iter().skip(offset).take(limit).collect();
    Ok(
        HttpResponse::Ok().json(RestResponse::succeed_with_data(AiAgentAttentionListDto {
            items,
            has_more,
            off_page_reminder_available: false,
        })),
    )
}

async fn read_action_permission_reasons(
    db: &crate::config::connection::DatabaseConnection,
    run: &str,
    requests: &[desk_diagnose_core::dynamic_run::PermissionRequest],
) -> Result<std::collections::BTreeMap<String, String>, DeskSignalError> {
    use crate::entity::agent_grant_reservation as reservation;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let rows = reservation::Entity::find()
        .filter(reservation::Column::RunId.eq(run))
        .filter(reservation::Column::GrantId.is_not_null())
        .all(&db.read())
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            desk_diagnose_core::permission_grant::permission_reason_for_grant(
                run,
                requests,
                row.grant_id.as_deref()?,
            )
            .map(|reason| (row.work_id.to_string(), reason.to_owned()))
        })
        .collect())
}

fn not_accessible() -> HttpResponse {
    HttpResponse::Ok().json(RestResponse::<()>::failed(
        DeskErrorCode::PERMISSION_ERROR,
        "AI Agent session not found or not accessible".to_string(),
    ))
}

#[utoipa::path(
    tag = TAG,
    summary = "Enable independent AI review for one owner conversation",
    request_body = ApprovalDelegationOpenBody,
    responses((status = 200, body = RestResponse<ApprovalDelegationDto>)),
)]
#[post("/my/ai-agent-session/approval-delegation/open")]
pub async fn open_ai_agent_approval_delegation(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<ApprovalDelegationOpenBody>,
) -> Result<HttpResponse, DeskSignalError> {
    if !crate::ai_agent_gate::global_ai_agent_gate().is_enabled() {
        return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::FEATURE_UNAVAILABLE,
            "AI Agent is disabled on this device".to_string(),
        )));
    }
    let db = crate::db::get_db();
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some((session_id, device_id)) = recovery::resolve(
        &SignalAgentSessionStore::new(db.clone()),
        &connection_map,
        &actor_id,
        &body.connection,
        body.session.as_deref(),
        body.conversation.as_deref(),
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    let now = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "invalid system clock",
        )
    })?;
    let delegation = crate::agent_approval_store::open_for_subject(
        db,
        &session_id,
        &actor_id,
        &device_id,
        body.expected_input_revision,
        body.owner_authorization_id.clone(),
        now,
    )
    .await
    .map_err(|_| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "Approval reviewer is unavailable or conversation state changed; refresh and retry",
        )
    })?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(
        ApprovalDelegationDto::from(&delegation),
    )))
}

#[utoipa::path(
    tag = TAG,
    summary = "Disable independent AI review for one owner conversation",
    request_body = ApprovalDelegationCloseBody,
    responses((status = 200, body = RestResponse<ApprovalDelegationDto>)),
)]
#[post("/my/ai-agent-session/approval-delegation/close")]
pub async fn close_ai_agent_approval_delegation(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<ApprovalDelegationCloseBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let db = crate::db::get_db();
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some((session_id, device_id)) = recovery::resolve(
        &SignalAgentSessionStore::new(db.clone()),
        &connection_map,
        &actor_id,
        &body.connection,
        body.session.as_deref(),
        body.conversation.as_deref(),
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    let now = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "invalid system clock",
        )
    })?;
    let delegation = crate::agent_approval_store::close_for_subject(
        db,
        &session_id,
        &actor_id,
        &device_id,
        &body.delegation_id,
        &body.owner_decision_id,
        now,
    )
    .await
    .map_err(|_| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "Approval delegation changed; refresh and retry",
        )
    })?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(
        ApprovalDelegationDto::from(&delegation),
    )))
}

#[utoipa::path(
    tag = TAG,
    summary = "Pause, resume or cancel one owner-approved AI Agent goal",
    request_body = AiAgentGoalControlBody,
    responses((status = 200, body = RestResponse<AiAgentGoalDto>)),
)]
#[post("/my/ai-agent-session/goal/control")]
pub async fn control_ai_agent_goal(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<AiAgentGoalControlBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let action = body.owner_action();
    let db = crate::db::get_db();
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some((session_id, device_id)) = recovery::resolve(
        &SignalAgentSessionStore::new(db.clone()),
        &connection_map,
        &actor_id,
        &body.connection,
        body.session.as_deref(),
        body.conversation.as_deref(),
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    let goal = crate::agent_goal_store::apply_owner_action(
        db,
        &session_id,
        &actor_id,
        &device_id,
        &body.goal_id,
        body.expected_state_version,
        action,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await?
    .ok_or_else(|| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "Goal state changed or a segment is still running; refresh and retry",
        )
    })?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(AiAgentGoalDto::from(&goal))))
}

#[utoipa::path(
    tag = TAG,
    summary = "Approve or deny an AI-proposed AI Agent goal",
    request_body = AiAgentGoalOpenDecisionBody,
    responses((status = 200, body = RestResponse<AiAgentGoalOpenDecisionDto>)),
)]
#[post("/my/ai-agent-session/goal/open-decision")]
pub async fn decide_ai_agent_goal_open(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<AiAgentGoalOpenDecisionBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let db = crate::db::get_db();
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some((session_id, device_id)) = recovery::resolve(
        &SignalAgentSessionStore::new(db.clone()),
        &connection_map,
        &actor_id,
        &body.connection,
        body.session.as_deref(),
        body.conversation.as_deref(),
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    let (request, goal) = crate::agent_goal_open_store::decide_for_subject(
        db,
        &session_id,
        &actor_id,
        &device_id,
        &body.request_id,
        body.approve,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .map_err(|_| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "Goal proposal changed or its model is unavailable; refresh and retry",
        )
    })?
    .ok_or_else(|| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "Goal proposal is no longer pending; refresh the conversation",
        )
    })?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(
        AiAgentGoalOpenDecisionDto::from_result(&request, goal.as_ref()),
    )))
}

#[utoipa::path(
    tag = TAG,
    summary = "Read a AI Agent conversation snapshot (browser view)",
    params(
        ("connection" = Option<String>, Query, description = "Target connection id"),
        ("scheduled_task" = Option<String>, Query, description = "Task id; requires scheduled_run and excludes other selectors"),
        ("scheduled_run" = Option<String>, Query, description = "Public occurrence id"),
        ("conversation" = Option<String>, Query, description = "Client conversation intent"),
        ("session" = Option<String>, Query, description = "Opaque session id from history list"),
        ("message_before" = Option<String>, Query, description = "Exclusive older-message cursor"),
        ("message_around" = Option<String>, Query, description = "Original message anchor; excludes message_before"),
        ("message_limit" = Option<usize>, Query, description = "Message page size, 1 through 100"),
        ("known_sections" = Option<String>, Query, description = "Held sections as name:digest pairs separated by commas; matching sections are omitted. Ignored for paged reads"),
    ),
    responses((status = 200, description = "Conversation snapshot, or a uniform \
        not-found/not-accessible response", body = RestResponse<AiAgentSessionSnapshotDto>)),
)]
#[get(
    "/my/ai-agent-session",
    wrap = "actix_web::middleware::Compress::default()"
)]
pub async fn get_ai_agent_session(
    connection_map: web::Data<SharedConnectionMap>,
    query: web::Query<AiAgentSessionQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    let request_started = std::time::Instant::now();
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let store = SignalAgentSessionStore::new(crate::db::get_db().clone());
    use AiAgentSnapshotSelection::{DeviceIntent, PersonalIntent, Saved, Scheduled};
    let selected = match query.snapshot_selection() {
        Err(_) => return Ok(not_accessible()),
        Ok(Scheduled { task, run }) => {
            match crate::schedule_store::ScheduleStore::new(crate::db::get_db().clone())
                .resolve_run_session(SINGLE_ACCOUNT_USER_ID, task, run)
                .await
            {
                Ok(subject) => Some(subject),
                Err(crate::schedule_store::ScheduleStoreError::Backend(_)) => {
                    return Err(DeskSignalError::new_custom_error(
                        DeskErrorCode::SYSTEM_ERROR,
                        "scheduled history unavailable",
                    ));
                }
                Err(_) => return Ok(not_accessible()),
            }
        }
        Ok(Saved { session }) => store
            .recovery_device(session, &actor_id)
            .await
            .map_err(|_| {
                DeskSignalError::new_custom_error(
                    DeskErrorCode::PERMISSION_ERROR,
                    "AI Agent session not found or not accessible",
                )
            })?
            .map(|device| (session.to_owned(), device)),
        Ok(PersonalIntent { conversation }) => Some((
            derive_agent_conversation_key(
                &actor_id,
                AgentConversationScope::Personal,
                conversation,
            ),
            String::new(),
        )),
        Ok(DeviceIntent {
            connection,
            conversation,
        }) => {
            recovery::resolve(
                &store,
                &connection_map,
                &actor_id,
                connection,
                None,
                Some(conversation),
            )
            .await?
        }
    };
    let Some((session_id, target_audience)) = selected else {
        return Ok(not_accessible());
    };
    // Read queue receipts before the session: a request committed in between
    // then appears in the session messages instead of in neither view.
    let main_requests = desk_agent_data_store::main_request::receipts(
        &crate::db::get_db().read(),
        &actor_id,
        &session_id,
        None,
    )
    .await;
    // The snapshot reader applies its current subject checks; selectors are not authority.
    let snapshot_started = std::time::Instant::now();
    let snapshot = store
        .read_agent_snapshot_for_subject(&session_id, &actor_id, &target_audience)
        .await
        .map_err(|error| {
            DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.message)
        })?;
    if snapshot_started.elapsed().as_millis() >= 1_000 {
        log::info!(
            "[turn-timing] read session snapshot: selected_after_ms={}, snapshot_ms={}",
            request_started.elapsed().as_millis() - snapshot_started.elapsed().as_millis(),
            snapshot_started.elapsed().as_millis()
        );
    }
    match snapshot {
        Some(snapshot) => {
            let mut background_tasks: Vec<BackgroundTaskDto> = snapshot
                .background_tasks
                .into_iter()
                .map(Into::into)
                .collect();
            let mut command_tasks = command_tasks::list(crate::db::get_db(), &session_id).await?;
            command_tasks::name_devices(
                connection_map.get_ref(),
                &mut background_tasks,
                &mut command_tasks,
            )
            .await;
            let conversation_schema_version = snapshot.conversation_schema_version;
            let citation_source_device_ref = snapshot.citation_source_device_ref;
            let capability_grants = snapshot.capability_grants;
            let goal = snapshot.goal;
            let pending_goal_open_request = snapshot.pending_goal_open_request;
            let snapshot = snapshot.session;
            let approval_delegation = crate::agent_approval_store::load_latest_for_subject(
                crate::db::get_db(),
                &session_id,
                &actor_id,
                &target_audience,
            )
            .await
            .map_err(|_| {
                DeskSignalError::new_custom_error(
                    DeskErrorCode::SYSTEM_ERROR,
                    "approval delegation snapshot unavailable",
                )
            })?;
            let approval_reason = crate::approval_model_provider::load(&crate::db::get_db().read())
                .await?
                .unavailable_reason()
                .map(str::to_owned);
            let action_permission_reasons = read_action_permission_reasons(
                crate::db::get_db(),
                &session_id,
                &snapshot.permission_requests,
            )
            .await?;
            let counts = evidence_counts(&snapshot.messages, &snapshot.context_attachments);
            let decided_request_ids: Vec<&str> = snapshot
                .permission_requests
                .iter()
                .filter(|request| {
                    matches!(
                        request.state,
                        desk_diagnose_core::dynamic_run::PermissionRequestState::Approved
                            | desk_diagnose_core::dynamic_run::PermissionRequestState::PartiallyApproved
                            | desk_diagnose_core::dynamic_run::PermissionRequestState::Denied
                    )
                })
                .map(|request| request.request_id.as_str())
                .collect();
            let decisions = store
                .permission_decision_events_for_snapshot(
                    crate::agent_session_store::PermissionDecisionSubject {
                        conversation_id: &session_id,
                        actor_id: &actor_id,
                        device_id: &target_audience,
                    },
                    snapshot.last_event_seq,
                    snapshot.input_revision,
                    &decided_request_ids,
                )
                .await
                .map_err(|error| {
                    DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.message)
                })?;
            let handed_off_permissions =
                crate::agent_approval_store::handed_off_permission_request_ids_on(
                    &crate::db::get_db().read(),
                    &session_id,
                    &actor_id,
                    &target_audience,
                    &snapshot.permission_requests,
                )
                .await
                .unwrap_or_default();
            let permission_requests = snapshot
                .permission_requests
                .into_iter()
                .map(|request| {
                    let decision = decisions.get(&request.request_id);
                    let awaiting_owner = request.state
                        == desk_diagnose_core::dynamic_run::PermissionRequestState::Pending
                        && (desk_diagnose_core::approval_review::requires_owner_decision(&request)
                            || handed_off_permissions.contains(&request.request_id));
                    PermissionRequestDto::with_file_evidence(
                        request,
                        &session_id,
                        &snapshot.messages,
                    )
                    .with_decision(decision)
                    .with_awaiting_owner(awaiting_owner)
                })
                .collect();
            let visual_evidence = desk_diagnose_core::visual_evidence::durable_projection(
                &snapshot.visual_evidence,
                u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0),
            );
            let agent_policy = crate::agent_data_config::policy(crate::db::get_db()).await;
            let conversation_limits = agent_policy.limits.conversation.clone();
            // Citation rows bind the answer's output envelope, collected before the DTO projection drops it.
            let answer_outputs = snapshot
                .messages
                .iter()
                .filter_map(|message| {
                    message
                        .data_envelope
                        .as_ref()
                        .map(|output| (message.message_id.clone(), output.envelope_id.clone()))
                })
                .collect::<std::collections::BTreeMap<_, _>>();
            let device_names = if snapshot.device_aliases.is_empty() {
                std::collections::BTreeMap::new()
            } else {
                let registry = connection_map.get_ref().read().await;
                snapshot
                    .device_aliases
                    .keys()
                    .filter_map(|reference| {
                        let state = registry.current_oss_server(reference).filter(|state| {
                            !state.lifecycle.is_retired()
                                && state
                                    .model
                                    .ai_agent_settings
                                    .as_ref()
                                    .is_some_and(|settings| settings.enabled)
                        })?;
                        let name = state
                            .model
                            .peer
                            .display_name
                            .as_deref()
                            .filter(|name| !name.is_empty())?;
                        Some((reference.clone(), name.to_owned()))
                    })
                    .collect()
            };
            let citation_candidates: Vec<desk_diagnose_core::chat::ChatMessage> = snapshot
                .messages
                .iter()
                .filter(|message| {
                    message.role == desk_diagnose_core::chat::ChatRole::Assistant
                        && message.text.contains("〔来源:")
                        && message.data_envelope.as_ref().is_some_and(
                            desk_diagnose_core::ai_agent::source_registry::is_native_output_policy_source_envelope,
                        )
                })
                .cloned()
                .collect();
            let mut message_page =
                desk_signal_facade::controller::ai_agent_session::project_snapshot_message_window_with_devices(
                    snapshot.messages,
                    query.message_before.as_deref(),
                    query.message_around.as_deref(),
                    query.message_limit,
                    conversation_limits.page_bytes as usize,
                    desk_signal_facade::controller::ai_agent_session::SnapshotDeviceDisplay {
                        aliases: Some(&snapshot.device_aliases),
                        names: Some(&device_names),
                        owner_uploads: Some(&snapshot.owner_uploads),
                        device_uploads: Some(&snapshot.device_uploads),
                    },
                )
            .map_err(|message| {
                DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, message)
            })?;
            let answers = message_page
                .messages
                .iter()
                .filter(|message| message.role == "assistant")
                .map(|message| {
                    (
                        message.id.clone(),
                        citation_candidates
                            .iter()
                            .find(|m| m.message_id == message.id)
                            .map_or_else(|| message.text.clone(), |m| m.text.clone()),
                        answer_outputs.get(&message.id).cloned(),
                    )
                })
                .collect::<Vec<_>>();
            let needs_citations = answers
                .iter()
                .any(|(_, text, output)| output.is_some() || text.contains("〔来源:"));
            let citations = if !needs_citations {
                Default::default()
            } else {
                let repair = crate::agent_data_store::CitationRepairContext {
                    conversation_schema_version,
                    source_device_ref: citation_source_device_ref.as_deref(),
                    messages: &citation_candidates,
                };
                match crate::agent_data_store::load_citations_on(
                    &crate::db::get_db().read(),
                    &actor_id,
                    &session_id,
                    &answers,
                    u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0),
                    &agent_policy,
                    Some(repair),
                )
                .await
                {
                    Ok(value) => value,
                    Err(_) => {
                        log::warn!("agent snapshot retained without optional citation metadata");
                        for message in &mut message_page.messages {
                            if message.role == "assistant" {
                                message.citations_incomplete = true;
                            }
                        }
                        Default::default()
                    }
                }
            };
            let message_page = message_page
                .with_citations(
                    citations,
                    conversation_limits.page_bytes as usize,
                    query.message_around.as_deref(),
                )
                .map_err(|message| {
                    DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, message)
                })?;
            let device_aliases = snapshot
                .device_aliases
                .iter()
                .map(|(device_ref, alias)| (alias.clone(), device_ref.clone()))
                .collect();
            let complete = AiAgentSessionSnapshotDto {
                temporary_conversation: snapshot.temporary_conversation,
                control_revision: snapshot.control_revision,
                main_stopped: snapshot.main_stopped,
                subagents: snapshot.subagents,
                action_permission_reasons,
                device_aliases,
                file_scope: FileScopeDto::with_device_refs(&snapshot.file_scope, |id| {
                    Some(id.into())
                })
                .with_input_reports(snapshot.input_reports),
                terminal_error: snapshot.terminal_error,
                goal: goal.as_ref().map(AiAgentGoalDto::from),
                pending_goal_open_request: pending_goal_open_request
                    .as_ref()
                    .map(AiAgentGoalOpenRequestDto::from),
                skill_proposals: crate::agent_skills::conversation_proposals(
                    crate::db::get_db(),
                    &actor_id,
                    &session_id,
                )
                .await
                .unwrap_or_else(|_| {
                    log::warn!("agent snapshot retained without skill proposals");
                    Vec::new()
                }),
                decision_pause: match &snapshot.decision_pause {
                    Some(pause) => crate::decision_resume::pause_view_on(
                        crate::db::get_db(),
                        &session_id,
                        &actor_id,
                        pause,
                    )
                    .await
                    .ok(),
                    None => None,
                },
                approval_delegation: approval_delegation
                    .as_ref()
                    .map(ApprovalDelegationDto::from),
                approval_model_readiness: ApprovalModelReadinessDto {
                    available: approval_reason.is_none(),
                    reason: approval_reason,
                },
                session_id: session_id.clone(),

                context_usage: snapshot.context_usage.map(Into::into),
                interactive_message_id: snapshot.interactive_message_id,
                session_generation: snapshot.session_generation,
                seq: snapshot.seq,
                active: snapshot.active,
                request_id: snapshot.request_id,
                active_execution_generation: snapshot.active_execution_generation,
                unresolved_outcome: snapshot.unresolved_action.map(|action| UnknownOutcomeDto {
                    work_id: action.work_id,
                    action_request_id: action.action_request_id,
                    execution_id: action.execution_id,
                    work_kind: action.kind.as_str().to_string(),
                }),
                latest_input_seq: snapshot.latest_input_seq,
                input_revision: snapshot.input_revision,
                handled_input_seq: snapshot.handled_input_seq,
                steer_target: snapshot
                    .steer_target
                    .filter(|_| goal.as_ref().is_none_or(|goal| goal.state.is_terminal())),
                steering_members: snapshot.steering_members,
                main_requests: main_requests.map_err(|error| {
                    DeskSignalError::new_custom_error(
                        DeskErrorCode::SYSTEM_ERROR,
                        &error.into_agent_error().message,
                    )
                })?,
                task_status_projection: snapshot.task_status_projection.map(Into::into),
                permission_requests,
                background_tasks,
                command_tasks,
                capability_grants: capability_grants.into_iter().map(Into::into).collect(),
                evidence_counts: counts,
                section_digests: std::collections::BTreeMap::new(),
                omitted_sections: Vec::new(),
                visual_evidence,
                messages: message_page.messages,
                message_page: message_page.page,
                context_notices: snapshot
                    .context_notices
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                context_attachments: snapshot
                    .context_attachments
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                pending_safety_review: false,
                pending_safety_message_ids: Vec::new(),
                safety_retraction_revision: 0,
            };
            // A paged read always carries its whole page.
            let known = if query.message_before.is_none() && query.message_around.is_none() {
                query.known_sections.as_deref()
            } else {
                None
            };
            let body = sectioned_snapshot(&complete, known).map_err(|error| {
                DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.to_string())
            })?;
            Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(body)))
        }
        None => Ok(not_accessible()),
    }
}

#[utoipa::path(
    tag = TAG,
    summary = "Revoke one owner-scoped AI Agent capability grant",
    request_body = CapabilityGrantRevokeBody,
    responses((status = 200, description = "Revoked grant metadata; no work is dispatched", body = RestResponse<CapabilityGrantDto>)),
)]
#[post("/my/ai-agent-session/capability-grant/revoke")]
pub async fn revoke_ai_agent_capability_grant(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<CapabilityGrantRevokeBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let Some(target_audience) =
        permission_device(&connection_map, body.connection.as_deref()).await
    else {
        return Ok(not_accessible());
    };
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some(session_id) = selected_permission_session_id(
        &actor_id,
        &target_audience,
        body.session.as_deref(),
        body.conversation.as_deref(),
    ) else {
        return Ok(not_accessible());
    };
    let session = SignalAgentSessionStore::new(crate::db::get_db().clone())
        .read_snapshot_for_subject(&session_id, &actor_id, &target_audience)
        .await
        .map_err(|error| {
            DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.message)
        })?;
    if session.is_none() {
        return Ok(not_accessible());
    }
    let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "system clock predates Unix epoch",
        )
    })?;
    let grant =
        crate::capability_grant_store::SignalCapabilityGrantStore::new(crate::db::get_db().clone())
            .revoke_for_run(
                &body.grant_id,
                &actor_id,
                &target_audience,
                &session_id,
                now_unix_ms,
                &body.reason,
            )
            .await
            .map_err(|error| {
                DeskSignalError::new_custom_error(
                    DeskErrorCode::PRECONDITION_FAILED,
                    &error.to_string(),
                )
            })?;
    Ok(
        HttpResponse::Ok().json(RestResponse::succeed_with_data(CapabilityGrantDto::from(
            grant,
        ))),
    )
}

async fn permission_device(
    connections: &SharedConnectionMap,
    connection: Option<&str>,
) -> Option<String> {
    let Some(connection) = connection else {
        return Some(String::new());
    };
    let map = connections.read().await;
    let target = map.get(connection)?;
    if target.auth_context.auth_kind != AuthKind::TokenAuth
        || target.auth_context.remote_desk_type != RemoteDeskTypeEnum::Server
    {
        return None;
    }
    target
        .client_id
        .as_ref()
        .filter(|id| !id.is_empty())
        .cloned()
}

#[utoipa::path(
    tag = TAG,
    summary = "Decide one pending AI Agent permission request",
    request_body = PermissionDecisionBody,
    responses((status = 200, description = "Durable decision projection; no tool is dispatched", body = RestResponse<PermissionDecisionResponse>)),
)]
#[post("/my/ai-agent-session/permission-decision")]
pub async fn decide_ai_agent_permission(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<PermissionDecisionBody>,
) -> Result<HttpResponse, DeskSignalError> {
    if !crate::ai_agent_gate::global_ai_agent_gate().is_enabled() {
        return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::FEATURE_UNAVAILABLE,
            "AI Agent is disabled on this device".to_string(),
        )));
    }
    decide_permission_on(crate::db::get_db(), connection_map, body).await
}

pub(crate) async fn decide_permission_on(
    db: &crate::config::connection::DatabaseConnection,
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<PermissionDecisionBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let store = SignalAgentSessionStore::new(db.clone());
    let personal_request = if let Some(session_id) = selected_permission_session_id(
        &actor_id,
        "",
        body.session.as_deref(),
        body.conversation
            .as_deref()
            .filter(|_| body.connection.is_none()),
    ) {
        store
            .read_snapshot_for_subject(&session_id, &actor_id, "")
            .await
            .map_err(|error| {
                DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.message)
            })?
            .and_then(|snapshot| {
                snapshot.permission_requests.into_iter().find(|request| {
                    request.request_id == body.request_id && request.selected_device_id().is_some()
                })
            })
    } else {
        None
    };
    let selected_device = personal_request.as_ref().and_then(|request| {
        let device = request.selected_device_id()?;
        let connection = if let Some(read) = request.selected_device_target() {
            read.connection_id.as_str()
        } else {
            request.exact_command()?.target_connection_id()
        };
        Some((device, connection))
    });
    // A device that went offline, reconnected or restarted its session since the
    // request turns the owner's approval into a system refusal the model sees,
    // so the conversation continues instead of keeping an undecidable card.
    let mut stale_target = None;
    let connection = if let Some((device, connection)) = selected_device {
        if body
            .connection
            .as_deref()
            .is_some_and(|supplied| supplied != connection)
        {
            return Ok(not_accessible());
        }
        let current = {
            let map = connection_map.read().await;
            match map
                .current_oss_server(device)
                .filter(|state| !state.lifecycle.is_retired())
            {
                Some(state)
                    if !state
                        .model
                        .ai_agent_settings
                        .as_ref()
                        .is_some_and(|settings| settings.enabled) =>
                {
                    return Ok(not_accessible());
                }
                state => state.map(|state| state.model.connection_id.clone()),
            }
        };
        let readiness = current.as_deref().and_then(|current| {
            crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(current, jiff::Timestamp::now())
        });
        stale_target = personal_request.as_ref().and_then(|request| {
            desk_diagnose_core::permission_grant::stale_approval_target(
                request,
                current.as_deref().map(|connection_id| {
                    desk_diagnose_core::permission_grant::CurrentApprovalTarget {
                        connection_id,
                        readiness: readiness.as_ref().map(|record| {
                            (
                                record.readiness.revision,
                                record.readiness.interactive_session_incarnation.as_str(),
                            )
                        }),
                    }
                }),
            )
        });
        stale_target.is_none().then_some(connection)
    } else {
        body.connection.as_deref()
    };
    let target_audience = if selected_device.is_some() {
        String::new()
    } else {
        let Some(audience) = permission_device(&connection_map, connection).await else {
            // A device conversation is found through the device's current
            // connection; after a reconnect the page must reopen it.
            return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                DeskErrorCode::REMOTE_DESK_OFFLINE,
                "The device disconnected or reconnected; reopen its conversation".to_string(),
            )));
        };
        audience
    };
    let Some(session_id) = selected_permission_session_id(
        &actor_id,
        &target_audience,
        body.session.as_deref(),
        body.conversation.as_deref(),
    ) else {
        return Ok(not_accessible());
    };
    if connection.is_none() && stale_target.is_none() && body.carrier_id.is_some() {
        return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::INVALID_PARAMS,
            "carrierId is only valid when approving an interactive command".into(),
        )));
    }
    let decisions: Vec<desk_diagnose_core::dynamic_run::PermissionDecisionItem> =
        body.items.clone().into_iter().map(Into::into).collect();
    if let Some(state) = store
        .replay_permission_decision_with_expected_request(
            &session_id,
            &actor_id,
            &target_audience,
            &body.request_id,
            &decisions,
            body.expected_run_request_id.as_deref(),
        )
        .await
        .map_err(|error| {
            DeskSignalError::new_custom_error(DeskErrorCode::PRECONDITION_FAILED, &error.message)
        })?
    {
        return Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(
            PermissionDecisionResponse {
                state: state.into(),
            },
        )));
    }
    let now_dt = jiff::Timestamp::now();
    let now_unix_ms = u64::try_from(now_dt.as_millisecond()).map_err(|_| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "system clock predates Unix epoch",
        )
    })?;
    let readiness = connection
        .map(|connection| {
            crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(connection, now_dt)
                .ok_or_else(|| {
                    DeskSignalError::new_custom_error(
                        DeskErrorCode::PRECONDITION_FAILED,
                        "target capability readiness is unavailable; refresh and retry",
                    )
                })
        })
        .transpose()?;
    let readiness_revision = readiness.as_ref().map_or(
        desk_diagnose_core::web_research::CENTRAL_WEB_READINESS_REVISION,
        |record| record.readiness.revision,
    );
    let implicit_fresh_object_refs = readiness
        .as_ref()
        .into_iter()
        .flat_map(|record| record.readiness.context_references.iter())
        .filter(|reference| {
            matches!(
                reference.object_ref.object_kind,
                desk_agent_protocol::computer_use::ObjectKind::BrowserSurface
                    | desk_agent_protocol::computer_use::ObjectKind::Application
                    | desk_agent_protocol::computer_use::ObjectKind::Range
                    | desk_agent_protocol::computer_use::ObjectKind::Document
                    | desk_agent_protocol::computer_use::ObjectKind::Slide
            )
        })
        .map(|reference| reference.object_ref.clone())
        .collect::<Vec<_>>();
    let reports = readiness
        .as_ref()
        .map(|record| provider_readiness_reports(&record.readiness))
        .transpose()
        .map_err(|error| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                &format!("invalid target capability readiness: {error}"),
            )
        })?
        .unwrap_or_default();
    let search_config = crate::web_search_config::read(db).await?;
    let registry = ai_agent_provider_registry().with_web_search_binding(search_config.binding());
    let policy_session = match connection {
        Some(_) => {
            crate::command_policy::stored_session(db, &session_id, &actor_id, &target_audience)
                .await
                .ok()
                .flatten()
        }
        None => None,
    };
    let registry = if let Some(connection) = connection
        && let Some(session) = policy_session.as_deref()
        && let Ok(policy) = crate::command_policy::current(
            db,
            connection_map.as_ref(),
            connection,
            &actor_id,
            session,
            now_unix_ms,
        )
        .await
    {
        registry.with_command_policy(policy)
    } else {
        registry
    };
    let inventory = project_capability_availability(
        &registry,
        desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner,
        now_unix_ms,
        desk_diagnose_core::capability_availability::agent_central_capability_readiness(
            search_config.configured(),
            connection.is_some(),
        ),
        reports,
    )
    .map_err(|error| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            &format!("invalid target capability inventory: {error}"),
        )
    })?;
    // An approved interactive command binds the owner's ready terminal carrier,
    // reserved before the decision is written and released if it fails. A
    // replay of a committed decision returned above and consumes nothing.
    let pending_request = if personal_request.is_some() {
        personal_request.clone()
    } else {
        store
            .read_snapshot_for_subject(&session_id, &actor_id, &target_audience)
            .await
            .map_err(|error| {
                DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.message)
            })?
            .and_then(|snapshot| {
                snapshot
                    .permission_requests
                    .into_iter()
                    .find(|request| request.request_id == body.request_id)
            })
    };
    // A stale request is refused and binds no terminal carrier.
    let interactive = match pending_request
        .as_ref()
        .filter(|_| stale_target.is_none())
        .map(|request| {
            desk_diagnose_core::command_confirmation::interactive_approval(
                &session_id,
                request,
                &decisions,
                body.carrier_id.as_deref(),
            )
        }) {
        None if body.carrier_id.is_some() => {
            return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                DeskErrorCode::INVALID_PARAMS,
                "carrierId is only valid when approving an interactive command".into(),
            )));
        }
        None | Some(Ok(None)) => None,
        Some(Ok(Some(approval))) => Some(approval),
        Some(Err(
            desk_diagnose_core::command_confirmation::CarrierUsageError::CarrierNotAllowed,
        )) => {
            return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                DeskErrorCode::INVALID_PARAMS,
                "carrierId is only valid when approving an interactive command".into(),
            )));
        }
        Some(Err(desk_diagnose_core::command_confirmation::CarrierUsageError::CarrierRequired)) => {
            return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                DeskErrorCode::EXEC_PTY_CARRIER_UNAVAILABLE,
                "open the interactive terminal before approving this command".into(),
            )));
        }
    };
    let consumed = match (&interactive, body.carrier_id.as_deref()) {
        (Some(approval), Some(carrier_id)) => {
            if !crate::exec_pty_carrier::global_exec_pty_carriers().consume_for_approval(
                carrier_id,
                None,
                &approval.target_connection_id,
                &approval.exec_request_id,
            ) {
                return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                    DeskErrorCode::EXEC_PTY_CARRIER_UNAVAILABLE,
                    "the interactive terminal is no longer ready; reopen it and approve again"
                        .into(),
                )));
            }
            Some((carrier_id.to_owned(), approval.exec_request_id.clone()))
        }
        _ => None,
    };
    let now = desk_utils::datetime::rfc3339(now_dt);
    let decision = store
        .decide_permission_request_with_expected_request(
            crate::agent_session_store::PermissionDecisionSubject {
                conversation_id: &session_id,
                actor_id: &actor_id,
                device_id: &target_audience,
            },
            &body.request_id,
            decisions,
            PermissionGrantIssuanceContext {
                surface: desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner,
                registry: &registry,
                inventory: &inventory,
                readiness_revision,
                now_unix_ms,
                implicit_fresh_object_refs: &implicit_fresh_object_refs,
            },
            &now,
            body.expected_run_request_id.as_deref(),
            stale_target,
        )
        .await
        .map_err(|error| {
            if let Some((carrier_id, exec_request_id)) = &consumed {
                crate::exec_pty_carrier::global_exec_pty_carriers()
                    .release_failed_approval(carrier_id, exec_request_id);
            }
            DeskSignalError::new_custom_error(DeskErrorCode::PRECONDITION_FAILED, &error.message)
        })?;
    let goal_wake = if decision.newly_recorded && !target_audience.is_empty() {
        match crate::agent_goal_store::wake_for_permission_decision(
            db,
            &session_id,
            &actor_id,
            &target_audience,
            &body.request_id,
            desk_agent_data_store::datetime::to_database(now_dt),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                log::warn!("[ai-agent-goal] owner permission decision routing deferred: {error}");
                desk_diagnose_core::goal::GoalPermissionWake::Held
            }
        }
    } else {
        desk_diagnose_core::goal::GoalPermissionWake::NoGoal
    };
    if decision.newly_recorded
        && goal_wake == desk_diagnose_core::goal::GoalPermissionWake::NoGoal
        && let Some(snapshot) = store
            .read_snapshot_for_subject(&session_id, &actor_id, &target_audience)
            .await
            .map_err(|error| {
                DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.message)
            })?
    {
        let Some(question) =
            desk_diagnose_core::permission_resume::latest_user_requirement(&snapshot.messages)
                .map(|message| message.text.clone())
        else {
            return Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(
                PermissionDecisionResponse {
                    state: decision.state.into(),
                },
            )));
        };
        let resume_request_id = format!("permission-resume-{}", body.request_id);
        let resume_ask = AiAgentAsk {
            selected_issues: Vec::new(),
            target_refs: Vec::new(),
            client_timezone: String::new(),
            temporary_conversation: None,
            question,
            client_message_id: resume_request_id.clone(),
            conversation_id: snapshot.client_conversation_id,
            locale: None,
            // The orchestrator reloads the original input selection. Current
            // active context is not authority to expand a permission resume.
            selected_capability_ids: Vec::new(),
            terminal_output_ref: None,
            selected_attachment_ids: Vec::new(),
            intent: Default::default(),
            secret_inputs: Vec::new(),
            upload_ids: Vec::new(),
            explicit_skills: Vec::new(),
            device_uploads: Vec::new(),
            collaboration: None,
        };
        let resume_connections = connection_map.clone();
        let resume_db = db.clone();
        let resume_target_connection = if target_audience.is_empty() {
            String::new()
        } else {
            connection.unwrap_or_default().to_owned()
        };
        let resume_target_audience = target_audience.clone();
        let resume_session_id = session_id.clone();
        let resume_permission_request_id = body.request_id.clone();
        actix_web::rt::spawn(async move {
            crate::ai_agent_orchestrator::resume_after_permission_decision(
                resume_connections,
                resume_db,
                resume_request_id,
                resume_target_connection,
                SINGLE_ACCOUNT_USER_ID,
                resume_target_audience,
                resume_session_id,
                resume_permission_request_id,
                resume_ask,
            )
            .await;
        });
    }
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(
        PermissionDecisionResponse {
            state: decision.state.into(),
        },
    )))
}

#[utoipa::path(
    tag = TAG,
    summary = "Request cancellation of an authorized AI Agent background task",
    request_body = BackgroundCancelBody,
    responses((status = 200, description = "Durable cancellation intent; Provider delivery is asynchronous", body = RestResponse<BackgroundTaskDto>)),
)]
#[post("/my/ai-agent-session/background-task/cancel")]
pub async fn cancel_ai_agent_background_task(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<BackgroundCancelBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some((session_id, target_audience)) = recovery::resolve(
        &SignalAgentSessionStore::new(crate::db::get_db().clone()),
        &connection_map,
        &actor_id,
        &body.connection,
        body.session.as_deref(),
        body.conversation.as_deref(),
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    let original =
        crate::capability_grant_store::SignalCapabilityGrantStore::new(crate::db::get_db().clone())
            .request_computer_background_cancel(
                &body.task_id,
                &session_id,
                &actor_id,
                &target_audience,
                &body.request_id,
                &body.reason,
            )
            .await
            .map_err(|error| {
                DeskSignalError::new_custom_error(
                    DeskErrorCode::PRECONDITION_FAILED,
                    &error.to_string(),
                )
            })?;
    if let Some(record) = original {
        return Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(
            BackgroundTaskDto::from(record),
        )));
    }
    let store = crate::agent_background_task_store::SignalBackgroundTaskStore::new(
        crate::db::get_db().clone(),
    );
    store
        .request_cancel_for_subject(
            &body.task_id,
            &session_id,
            &actor_id,
            &target_audience,
            &body.request_id,
            &body.reason,
            &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        )
        .await
        .map_err(|error| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                &error.to_string(),
            )
        })?;
    let record = store
        .load(&body.task_id)
        .await
        .map_err(|error| {
            DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.to_string())
        })?
        .ok_or_else(|| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                "background task was not found or not accessible",
            )
        })?;
    Ok(
        HttpResponse::Ok().json(RestResponse::succeed_with_data(BackgroundTaskDto::from(
            record,
        ))),
    )
}

#[utoipa::path(
    tag = TAG,
    summary = "List recent AI Agent conversations for the selected scope",
    params(
        ("connection" = Option<String>, Query, description = "Target connection id; omit for personal conversations without a device"),
        ("limit" = Option<u64>, Query, description = "Maximum rows, default 30 and capped at 100"),
    ),
    responses((status = 200, description = "Authorized recent AI Agent sessions",
        body = RestResponse<AiAgentSessionListDto>)),
)]
#[get("/my/ai-agent-sessions")]
pub async fn list_ai_agent_sessions(
    connection_map: web::Data<SharedConnectionMap>,
    query: web::Query<AiAgentSessionListQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    let target_audience = if let Some(connection) = query.connection.as_deref() {
        let map = connection_map.read().await;
        let Some(target) = map.get(connection) else {
            return Ok(not_accessible());
        };
        if target.auth_context.auth_kind != AuthKind::TokenAuth
            || target.auth_context.remote_desk_type != RemoteDeskTypeEnum::Server
        {
            return Ok(not_accessible());
        }
        match target.client_id.as_deref() {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => return Ok(not_accessible()),
        }
    } else {
        String::new()
    };
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let limit = query.limit.unwrap_or(30).clamp(1, 100);
    let summaries = SignalAgentSessionStore::new(crate::db::get_db().clone())
        .list_ai_agent_sessions(&actor_id, &target_audience, limit)
        .await
        .map_err(|error| {
            DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.message)
        })?;
    let sessions = summaries
        .into_iter()
        .map(|summary| AiAgentSessionSummaryDto {
            session_id: summary.session_id,
            conversation_id: summary.client_conversation_id,
            title: summary.title,
            created_at: summary.created_at,
            updated_at: summary.updated_at,
            active: summary.active,
            message_count: summary.message_count,
        })
        .collect();
    Ok(
        HttpResponse::Ok().json(RestResponse::succeed_with_data(AiAgentSessionListDto {
            sessions,
        })),
    )
}

#[utoipa::path(tag = TAG, summary = "Delete a AI Agent conversation and stop its AI turn",
    request_body = DeleteAiAgentSessionBody,
    responses((status = 200, body = RestResponse<DeleteAiAgentSessionResponse>)))]
#[post("/my/ai-agent-session/delete")]
pub async fn delete_ai_agent_session(
    connection_map: web::Data<SharedConnectionMap>,
    query: web::Json<DeleteAiAgentSessionBody>,
) -> Result<HttpResponse, DeskSignalError> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let target_audience = if let Some(row) = crate::entity::agent_session::Entity::find()
        .filter(crate::entity::agent_session::Column::ConversationId.eq(&query.session))
        .filter(crate::entity::agent_session::Column::ActorId.eq(&actor_id))
        .one(crate::db::get_db())
        .await?
    {
        row.device_id
    } else if let Some(marker) =
        crate::entity::agent_file_recovery_cleanup::Entity::find_by_id(&query.session)
            .filter(crate::entity::agent_file_recovery_cleanup::Column::ActorId.eq(&actor_id))
            .one(crate::db::get_db())
            .await?
    {
        marker.device_id
    } else {
        return Ok(not_accessible());
    };
    if query.connection.is_none() != target_audience.is_empty() {
        return Ok(not_accessible());
    }
    let deleted = SignalAgentSessionStore::new(crate::db::get_db().clone())
        .delete_for_subject(&query.session, &actor_id, &target_audience)
        .await;
    let request = match deleted {
        Ok(request) => request,
        Err(_) => return Ok(not_accessible()),
    };
    crate::file_recovery_dispatch::notify();
    if let Some(request) = request {
        crate::ai_agent_orchestrator::cancellation::cancel(SINGLE_ACCOUNT_USER_ID, &request);
    }
    if let Some(cancel_target) = query.connection.clone() {
        let cancel_connections = connection_map.clone();
        let cancel_session = query.session.clone();
        actix_web::rt::spawn(async move {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                crate::agent_exec::cancel_conversation_commands(
                    &cancel_connections,
                    crate::db::get_db(),
                    &cancel_session,
                    &cancel_target,
                    &actor_id,
                ),
            )
            .await;
        });
    }
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(
        DeleteAiAgentSessionResponse {
            deleted: true,
            backup_cleanup_pending: !target_audience.is_empty(),
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::communication::{
        COMMUNICATION_SCHEMA_VERSION, CommunicationChannel, CommunicationDraftHandoff,
        CommunicationPrepareVerification, CommunicationSendAuthority, CommunicationSurfaceKind,
        CommunicationSurfaceRef, CommunicationSurfaceScope,
    };
    use desk_agent_protocol::data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance,
        DestinationIdentity, RetentionBoundary, Sensitivity,
    };
    use desk_diagnose_core::chat::{ChatMessage, ChatRole, ToolCallRef};
    use desk_diagnose_core::context_attachment::{
        AttachmentBounds, AttachmentObjectRef, AttachmentState, CONTEXT_ATTACHMENT_SCHEMA_VERSION,
        ContextAttachment, ContextAttachmentKind,
    };
    use desk_diagnose_core::session::AgentSessionSurface;

    #[test]
    fn snapshot_message_uses_the_manager_compatible_camel_case_shape() {
        let mut message = ChatMessage::text("m1", ChatRole::Assistant, "checking");
        message.tool_calls.push(ToolCallRef {
            id: "c1".into(),
            name: "system_read_info".into(),
            arguments_json: "{}".into(),
        });
        message.set_image(Some("data:image/jpeg;base64,AQID".into()));
        let value = serde_json::to_value(SnapshotMessageDto::from(message)).unwrap();
        assert_eq!(value["id"], "m1");
        assert_eq!(value["toolCalls"][0]["argumentsJson"], "{}");
        assert!(value.get("tool_calls").is_none());
        assert!(value.get("imageDataUrl").is_none());
        assert!(value.get("imageDataUrls").is_none());
        assert!(!value.to_string().contains("AQID"));

        let completion = ChatMessage::untrusted_output("done-1", "call-1", "task-1", "exit_code=0");
        let value = serde_json::to_value(SnapshotMessageDto::from(completion)).unwrap();
        assert_eq!(value["backgroundTaskId"], "task-1");
        assert!(value.get("background_task_id").is_none());
    }

    #[test]
    fn evidence_counts_follow_envelopes_and_valid_file_artifacts() {
        use desk_agent_protocol::computer_use::{
            ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass,
            CreatedFileArtifactOutput, ObjectKind, ObjectRef,
        };
        let envelope = |id: &str| DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.into(),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("{id}-blob"),
                sha256: "a".repeat(64),
                size_bytes: 7,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "test.provider".into(),
                source_tool_name: "test_tool".into(),
                source_object_id: None,
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: Vec::new(),
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: false,
            },
        };
        let created = |id: &str| {
            let digest = "b".repeat(64);
            let completed = ComputerActionCompleted {
                work_id: "work".into(),
                action_request_id: id.into(),
                execution_generation: "generation".into(),
                result: ComputerActionResultClass::Verified,
                facts: vec![],
                message: None,
                output: Some(ComputerActionOutput::FileArtifact(
                    CreatedFileArtifactOutput {
                        file: ObjectRef {
                            token: format!("{id}-file"),
                            snapshot_id: "snapshot".into(),
                            object_kind: ObjectKind::File,
                        },
                        file_name: "notes.txt".into(),
                        media_type: "text/plain".into(),
                        size_bytes: 3,
                        digest_sha256: digest.clone(),
                        content: ContentRef::Artifact {
                            artifact_id: format!("{id}-file"),
                            sha256: digest,
                            size_bytes: 3,
                            media_type: "text/plain".into(),
                        },
                    },
                )),
            };
            ChatMessage::tool_result(id, id, serde_json::to_string(&completed).unwrap())
        };
        // A valid output without an envelope is not counted.
        assert_eq!(
            evidence_counts(&[created("bare")], &[]),
            EvidenceCountsDto::default()
        );
        // Two outputs sharing one envelope: one node, two artifacts.
        let mut first = created("first");
        first.data_envelope = Some(envelope("shared"));
        let mut second = created("second");
        second.data_envelope = Some(envelope("shared"));
        assert_eq!(
            evidence_counts(&[first, second], &[]),
            EvidenceCountsDto {
                nodes: 1,
                artifacts: 2,
            }
        );
        // Nodes stop at the summary bound of 128.
        let many = (0..133)
            .map(|index| {
                let mut message = ChatMessage::text(format!("m{index}"), ChatRole::User, "x");
                message.data_envelope = Some(envelope(&format!("e{index:04}")));
                message
            })
            .collect::<Vec<_>>();
        assert_eq!(evidence_counts(&many, &[]).nodes, 128);
    }

    #[test]
    fn evidence_summary_is_bounded_metadata_only_and_checks_graph_integrity() {
        fn envelope(id: &str, sources: Vec<String>, digest: char) -> DataEnvelope {
            DataEnvelope {
                schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
                envelope_id: id.into(),
                content: ContentRef::ImmutableBlob {
                    blob_id: format!("{id}-blob"),
                    sha256: digest.to_string().repeat(64),
                    size_bytes: 7,
                    media_type: "application/json".into(),
                },
                provenance: DataProvenance {
                    source_provider_id: "test.provider".into(),
                    source_tool_name: "test_tool".into(),
                    source_object_id: None,
                    source_envelope_ids: sources,
                },
                sensitivity: Sensitivity::Sensitive,
                allowed_destinations: Vec::new(),
                retention: RetentionBoundary {
                    expires_at_unix_ms: None,
                    delete_with_run: false,
                },
            }
        }

        let mut user = ChatMessage::text(
            "user-1",
            ChatRole::User,
            "SECRET BODY C:\\private\\report.docx",
        );
        user.data_envelope = Some(envelope("user-envelope", Vec::new(), 'a'));
        let mut result = ChatMessage::tool_result(
            "result-1",
            "call-1",
            "SECRET TOOL OUTPUT C:\\private\\report.docx",
        );
        result.data_envelope = Some(envelope(
            "result-envelope",
            vec!["user-envelope".into()],
            'b',
        ));

        let summary = build_evidence_summary(&[user.clone(), result.clone()], &[]);
        assert!(summary.graph_complete);
        assert!(!summary.truncated);
        assert_eq!(summary.nodes.len(), 2);
        // The snapshot carries the counts of this same graph.
        assert_eq!(
            evidence_counts(&[user.clone(), result.clone()], &[]),
            EvidenceCountsDto {
                nodes: summary.nodes.len(),
                artifacts: summary.artifacts.len(),
            }
        );
        assert!(summary.missing_source_envelope_ids.is_empty());
        let json = serde_json::to_string(&summary).unwrap();
        assert!(!json.contains("SECRET"));
        assert!(!json.contains("private"));

        let handoff = CommunicationDraftHandoff {
            schema_version: COMMUNICATION_SCHEMA_VERSION,
            handoff_id: "outlook-handoff-1".into(),
            run_id: "run-1".into(),
            surface: CommunicationSurfaceRef {
                channel: CommunicationChannel::Email,
                kind: CommunicationSurfaceKind::OutlookNewDesktop,
                scope: CommunicationSurfaceScope::DesktopApplication {
                    application_id: "ms-outlook".into(),
                },
                device_id: "device-1".into(),
                os_session_id: "session-1".into(),
                adapter_id: "outlook-new-mailto".into(),
                adapter_version: "0.1.0".into(),
                profile_id: "profile-1".into(),
                account_id: "unverified-current-account".into(),
                revision: 1,
            },
            compose_id: "compose-1".into(),
            prepared_payload_sha256: "d".repeat(64),
            verification: CommunicationPrepareVerification::AssistiveUnverified,
            readback_payload_sha256: None,
            send_authority: CommunicationSendAuthority::ManualOnly,
            handed_off_at_unix_ms: 42,
        };
        handoff.validate().unwrap();
        let mut handoff_message = ChatMessage::tool_result(
            "handoff-result",
            "outlook-call",
            serde_json::to_string(&handoff).unwrap(),
        );
        handoff_message.data_envelope = Some(envelope(
            "handoff-envelope",
            vec!["result-envelope".into()],
            'd',
        ));
        let with_handoff = build_evidence_summary(&[user, result, handoff_message], &[]);
        assert!(with_handoff.graph_complete);
        assert_eq!(with_handoff.handoff_receipts.len(), 1);
        assert_eq!(
            with_handoff.handoff_receipts[0].surface_kind,
            "outlook_new_desktop"
        );
        assert_eq!(
            with_handoff.handoff_receipts[0].source_envelope_id,
            "handoff-envelope"
        );

        let mut orphan = ChatMessage::text("orphan", ChatRole::Assistant, "hidden");
        orphan.data_envelope = Some(envelope(
            "orphan-envelope",
            vec!["missing-envelope".into()],
            'c',
        ));
        let incomplete = build_evidence_summary(&[orphan], &[]);
        assert!(!incomplete.graph_complete);
        assert_eq!(
            incomplete.missing_source_envelope_ids,
            vec!["missing-envelope"]
        );
    }

    #[test]
    fn context_notice_uses_the_manager_compatible_compacted_shape() {
        let notice = desk_diagnose_core::model_context::ContextNotice::compacted("turn-7", 3, 19);
        let value = serde_json::to_value(ContextNoticeDto::from(notice)).unwrap();
        assert_eq!(value["kind"], "compacted");
        assert_eq!(value["checkpointGeneration"], 3);
        assert_eq!(value["coveredMessageCount"], 19);
    }

    #[test]
    fn attachment_snapshot_never_exposes_opaque_ref_or_egress_metadata() {
        let attachment = ContextAttachment {
            schema_version: CONTEXT_ATTACHMENT_SCHEMA_VERSION,
            attachment_id: "attachment-1".into(),
            client_request_id: "request-1".into(),
            actor_id: "owner".into(),
            device_id: "device".into(),
            surface: AgentSessionSurface::AiAgent,
            kind: ContextAttachmentKind::InteractiveSession,
            object_ref: AttachmentObjectRef {
                opaque_token: "never-send-this-token".into(),
                object_incarnation: "worker-1".into(),
                source_provider_id: "desktop.ui".into(),
                source_capability_id: "desktop.inspect.ui".into(),
            },
            bounds: AttachmentBounds {
                max_bytes: 1024,
                max_objects: 16,
            },
            display_summary: "current interactive session".into(),
            created_at_unix_ms: 100,
            expires_at_unix_ms: 200,
            envelope: DataEnvelope {
                schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
                envelope_id: "private-envelope".into(),
                content: ContentRef::EphemeralObservation {
                    observation_id: "private-observation".into(),
                    size_bytes: 1,
                    expires_at_unix_ms: 200,
                },
                provenance: DataProvenance {
                    source_provider_id: "desktop.ui".into(),
                    source_tool_name: "desktop_inspect_ui".into(),
                    source_object_id: Some("private-object".into()),
                    source_envelope_ids: Vec::new(),
                },
                sensitivity: Sensitivity::Sensitive,
                allowed_destinations: vec![DestinationIdentity::Model {
                    connection_id: "private-connection".into(),
                    connection_revision: 1,
                    model_id: "private-model".into(),
                    profile_revision: 1,
                }],
                retention: RetentionBoundary {
                    expires_at_unix_ms: Some(200),
                    delete_with_run: false,
                },
            },
            state: AttachmentState::Active,
        };
        let active = ContextAttachmentDto::from_at(attachment.clone(), 150);
        assert_eq!(active.state, "active");
        let expired = ContextAttachmentDto::from_at(attachment.clone(), 200);
        assert_eq!(expired.state, "stale");
        assert_eq!(expired.stale_reason.as_deref(), Some("expired"));

        let encoded = serde_json::to_string(&ContextAttachmentDto::from(attachment)).unwrap();
        assert!(encoded.contains("desktop.inspect.ui"));
        for secret in [
            "never-send-this-token",
            "private-envelope",
            "private-observation",
            "private-connection",
            "private-model",
            &"a".repeat(64),
        ] {
            assert!(!encoded.contains(secret));
        }
    }
}

mod context_summary;
pub use context_summary::get_ai_agent_context_summary;

mod images;
pub use images::{delete_agent_image, get_agent_image, list_agent_images};

mod attachments;
pub use attachments::{delete_agent_attachments, get_agent_attachment, list_agent_attachments};

pub use attachments::read_agent_attachment;

mod uploads;
pub use uploads::{delete_agent_uploads, upload_agent_file};
