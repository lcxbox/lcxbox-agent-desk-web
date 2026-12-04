//! Owner snapshot projection; command records never grant authority to execute.
use super::*;
use crate::entity::agent_exec_task as task;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};

pub(super) async fn list(
    db: &crate::config::connection::DatabaseConnection,
    run: &str,
) -> Result<Vec<CommandTaskDto>, DeskSignalError> {
    let mut result = Vec::new();
    // Keep active tasks visible even when the conversation has extensive history.
    for active in [true, false] {
        let query = task::Entity::find().filter(task::Column::ConversationId.eq(run));
        let query = if active {
            query.filter(task::Column::Status.is_in(["dispatching", "running", "unknown"]))
        } else {
            query.filter(task::Column::Status.is_not_in(["dispatching", "running", "unknown"]))
        };
        let rows = query
            .order_by_desc(task::Column::UpdatedAt)
            .order_by_desc(task::Column::Id)
            .limit(if active { 128 } else { 50 })
            .all(db)
            .await?;
        for row in rows {
            let disposition = row.disposition_json.as_deref().and_then(|value| {
                serde_json::from_str::<desk_agent_protocol::edge_exec::EdgeExecDisposition>(value)
                    .ok()
            });
            use desk_agent_protocol::edge_exec::EdgeExecDisposition;
            let outcome = match disposition {
                Some(EdgeExecDisposition::Executed { outcome }) => Some(outcome),
                Some(
                    EdgeExecDisposition::RejectedBeforeDispatch { error }
                    | EdgeExecDisposition::DispatchFailedBeforeWorker { error }
                    | EdgeExecDisposition::HostAtCapacity { error },
                ) => Some(desk_agent_protocol::AgentOutcome::Err(error)),
                _ => None,
            };
            let run_in_background = crate::agent_exec_store::run_mode(&row).is_background();
            let dispatched_at = row.created_at.to_rfc3339();
            result.push(
                CommandTaskDto::project(
                    row.target_device_id.clone(),
                    row.exec_request_id,
                    row.tool_call_id,
                    row.execution_generation,
                    if row.cancel_requested_at.is_some()
                        && matches!(row.status.as_str(), "dispatching" | "running" | "unknown")
                    {
                        "cancel_requested"
                    } else {
                        &row.status
                    },
                    row.updated_at.to_rfc3339(),
                    outcome,
                )
                .with_run(run_in_background, dispatched_at),
            );
        }
    }
    Ok(result)
}

/// The running background commands of the owner's conversations, subagents
/// included. A command whose outcome became unknown is not running.
pub(crate) async fn background_services(
    db: &crate::config::connection::DatabaseConnection,
    connections: &SharedConnectionMap,
    actor: &str,
) -> Result<Vec<BackgroundServiceDto>, DeskSignalError> {
    use crate::entity::{agent_capability_dispatch_outbox as outbox, agent_session};
    let rows = task::Entity::find()
        .filter(task::Column::RunMode.eq(crate::agent_exec_store::RUN_MODE_BACKGROUND))
        .filter(task::Column::Status.is_in([
            crate::agent_exec_store::STATUS_DISPATCHING,
            crate::agent_exec_store::STATUS_RUNNING,
        ]))
        .order_by_asc(task::Column::Id)
        .limit(256)
        .all(db)
        .await?;
    let mut services = Vec::with_capacity(rows.len());
    for row in rows {
        let stored = |conversation: String| {
            agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(conversation))
                .filter(agent_session::Column::ActorId.eq(actor))
                .one(db)
        };
        let Some(session_row) = stored(row.conversation_id.clone()).await? else {
            continue;
        };
        let Ok(session) = desk_diagnose_core::session::PersistedAgentSession::decode_json(
            &session_row.state_json,
        ) else {
            continue;
        };
        let command = outbox::Entity::find()
            .filter(outbox::Column::DispatchId.eq(&row.execution_generation))
            .one(db)
            .await?
            .and_then(|outbox| {
                serde_json::from_str::<crate::capability_grant_store::CapabilityDispatchPayload>(
                    &outbox.payload_json,
                )
                .ok()
            })
            .map(|payload| BackgroundServiceDto::command_summary(&payload.canonical_input_json))
            .unwrap_or_default();
        let device_name = connections
            .read()
            .await
            .current_oss_server(&row.target_device_id)
            .and_then(|host| host.model.peer.display_name.clone());
        let (navigation_session_id, workbench_id) = BackgroundServiceDto::navigation(&session);
        let (navigation_conversation_id, navigation_device_id) = if navigation_session_id
            == row.conversation_id
        {
            BackgroundServiceDto::conversation_target(&session, &session_row.device_id)
        } else {
            stored(navigation_session_id.clone())
                .await?
                .and_then(|root| {
                    desk_diagnose_core::session::PersistedAgentSession::decode_json(
                        &root.state_json,
                    )
                    .ok()
                    .map(|state| BackgroundServiceDto::conversation_target(&state, &root.device_id))
                })
                .unwrap_or_default()
        };
        services.push(BackgroundServiceDto {
            task_id: row.exec_request_id,
            execution_generation: row.execution_generation,
            session_id: row.conversation_id,
            navigation_session_id,
            workbench_id,
            navigation_conversation_id,
            navigation_device_id,
            device_id: row.target_device_id,
            device_name,
            command,
            dispatched_at: row.created_at.to_rfc3339(),
            stop_requested: row.cancel_requested_at.is_some(),
        });
    }
    Ok(services)
}

#[utoipa::path(tag = TAG, summary = "List the running background commands of the owner's AI Agent conversations",
    responses((status = 200, body = RestResponse<Vec<BackgroundServiceDto>>)))]
#[get("/my/ai-agent-session/background-services")]
pub async fn list_ai_agent_background_services(
    connections: web::Data<SharedConnectionMap>,
    session: Session,
) -> Result<HttpResponse, DeskSignalError> {
    if session
        .get_current_user::<CurrentUser>()
        .map_err(|error| {
            DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.to_string())
        })?
        .is_none()
    {
        return Ok(not_accessible());
    }
    let services = background_services(
        crate::db::get_db(),
        connections.get_ref(),
        &SINGLE_ACCOUNT_USER_ID.to_string(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(services)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[actix_web::test]
    async fn command_task_list_keeps_sessions_separate_and_active_tasks_visible() {
        use sea_orm::{ConnectionTrait, Schema};
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        db.execute(&Schema::new(db.get_database_backend()).entity_table(task::Entity))
            .await
            .unwrap();
        let store = crate::agent_exec_store::SignalAgentExecStore::new(db.clone());
        store
            .create(
                "request-a",
                "generation-a",
                "run-a",
                "call-a",
                "device",
                "device-1",
                desk_agent_data_store::datetime::utc_now(),
            )
            .await
            .unwrap();
        store
            .create(
                "request-b",
                "generation-b",
                "run-b",
                "call-b",
                "device",
                "device-1",
                desk_agent_data_store::datetime::utc_now(),
            )
            .await
            .unwrap();
        let tasks = list(&db, "run-a").await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].execution_generation, "generation-a");
        assert_eq!(tasks[0].device_id, "device-1");
        assert!(list(&db, "unrelated-run").await.unwrap().is_empty());
    }

    /// Only the owner's running background commands are listed, a subagent's
    /// with its root conversation to open; foreground, finished and unknown
    /// commands and another owner's are not.
    #[actix_web::test]
    async fn background_services_list_only_the_owners_running_services() {
        use sea_orm::{ActiveModelTrait, Set};
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let now = desk_agent_data_store::datetime::utc_now();
        let session = |conversation: &str, actor: &str, subagent_of: Option<&str>| {
            use desk_diagnose_core::session::PersistedAgentSession;
            let mut state = match subagent_of {
                Some(root) => PersistedAgentSession::subagent_for_test(
                    conversation,
                    actor,
                    "device-1",
                    root,
                    &[],
                ),
                None => PersistedAgentSession::new(
                    conversation,
                    actor,
                    "device-1",
                    1,
                    desk_agent_protocol::AgentScope {
                        granted: vec![],
                        expires_at: None,
                        policy_name: None,
                    },
                    &now.to_rfc3339(),
                ),
            };
            if subagent_of.is_none() {
                state.client_conversation_id = Some(format!("chat-{conversation}"));
            }
            crate::entity::agent_session::ActiveModel {
                conversation_id: Set(conversation.into()),
                actor_id: Set(actor.into()),
                device_id: Set("device-1".into()),
                state_json: Set(state.encode_json_for_storage().unwrap()),
                version: Set(state.version),
                lease_token: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
        };
        for model in [
            session("main", "1", None),
            session("child", "1", Some("main")),
            session("stranger", "2", None),
        ] {
            model.insert(&db).await.unwrap();
        }
        let store = crate::agent_exec_store::SignalAgentExecStore::new(db.clone());
        for (id, conversation, background, status) in [
            ("service", "main", true, "running"),
            ("child-service", "child", true, "dispatching"),
            ("foreground", "main", false, "running"),
            ("finished", "main", true, "done"),
            ("expired", "main", true, "unknown"),
            ("strangers", "stranger", true, "running"),
        ] {
            let row = store
                .create(
                    id,
                    &format!("{id}-generation"),
                    conversation,
                    id,
                    "host",
                    "device-1",
                    now,
                )
                .await
                .unwrap();
            let mut active: task::ActiveModel = row.into();
            active.status = Set(status.into());
            // A stop requested while the device is offline keeps the service
            // listed, marked.
            if id == "child-service" {
                active.cancel_requested_at = Set(Some(now));
            }
            if background {
                active.run_mode = Set(crate::agent_exec_store::RUN_MODE_BACKGROUND.into());
            }
            active.update(&db).await.unwrap();
        }
        let connections = SharedConnectionMap::new_oss();
        let services = background_services(&db, &connections, "1").await.unwrap();
        let rows: Vec<_> = services
            .iter()
            .map(|service| {
                (
                    service.task_id.as_str(),
                    service.session_id.as_str(),
                    service.navigation_session_id.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("service", "main", "main"),
                ("child-service", "child", "main"),
            ]
        );
        // A subagent's service opens its root conversation's page.
        for service in &services {
            assert_eq!(
                service.navigation_conversation_id.as_deref(),
                Some("chat-main")
            );
            assert_eq!(service.navigation_device_id.as_deref(), Some("device-1"));
        }
        assert_eq!(services[0].execution_generation, "service-generation");
        assert_eq!(services[0].device_id, "device-1");
        assert_eq!(services[0].device_name, None);
        let dispatched = store
            .find_by_generation("service-generation")
            .await
            .unwrap()
            .unwrap()
            .created_at
            .to_rfc3339();
        assert_eq!(services[0].dispatched_at, dispatched);
        assert_eq!(
            services
                .iter()
                .map(|service| service.stop_requested)
                .collect::<Vec<_>>(),
            vec![false, true]
        );
        // The command DTO carries the run mode and dispatch time too.
        let commands = list(&db, "main").await.unwrap();
        let service = commands
            .iter()
            .find(|task| task.task_id == "service")
            .unwrap();
        assert!(service.run_in_background);
        assert_eq!(service.dispatched_at.as_deref(), Some(dispatched.as_str()));
        let foreground = commands
            .iter()
            .find(|task| task.task_id == "foreground")
            .unwrap();
        assert!(!foreground.run_in_background);
    }
}

#[utoipa::path(tag = TAG, summary = "Request a durable stop for one original AI command generation",
    request_body = AiAgentCommandCancelBody, responses((status = 200, body = RestResponse<bool>)))]
#[post("/my/ai-agent-session/command/cancel")]
pub async fn cancel_ai_agent_command(
    connections: web::Data<SharedConnectionMap>,
    session: Session,
    body: web::Json<AiAgentCommandCancelBody>,
) -> Result<HttpResponse, DeskSignalError> {
    if session
        .get_current_user::<CurrentUser>()
        .map_err(|error| {
            DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.to_string())
        })?
        .is_none()
    {
        return Ok(not_accessible());
    }
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    let db = crate::db::get_db();
    let Some((run, device)) = recovery::resolve(
        &SignalAgentSessionStore::new(db.clone()),
        connections.get_ref(),
        &actor,
        &body.connection,
        Some(&body.session),
        None,
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    let requested = crate::agent_subagent_store::SubAgentStore::new(db.clone())
        .cancel_command_for_owner(
            &run,
            &actor,
            &device,
            &body.exec_request_id,
            &body.execution_generation,
            None,
        )
        .await
        .map_err(|_| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PERMISSION_ERROR,
                "Original command not found or not accessible",
            )
        })?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(requested)))
}
