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
    use crate::entity::agent_capability_dispatch_outbox as outbox;
    let db = db.read();
    let mut tasks = Vec::new();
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
            .all(&db)
            .await?;
        tasks.extend(rows);
    }
    // The command line is the canonical input recorded with the dispatch.
    let mut commands: std::collections::HashMap<String, String> = outbox::Entity::find()
        .filter(
            outbox::Column::DispatchId
                .is_in(tasks.iter().map(|row| row.execution_generation.clone())),
        )
        .all(&db)
        .await?
        .into_iter()
        .filter_map(|row| {
            let payload = serde_json::from_str::<
                crate::capability_grant_store::CapabilityDispatchPayload,
            >(&row.payload_json)
            .ok()?;
            Some((
                row.dispatch_id,
                CommandTaskDto::command_line(&payload.canonical_input_json),
            ))
        })
        .collect();
    let mut result = Vec::with_capacity(tasks.len());
    for row in tasks {
        let disposition = row.disposition_json.as_deref().and_then(|value| {
            serde_json::from_str::<desk_agent_protocol::edge_exec::EdgeExecDisposition>(value).ok()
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
        let command = commands
            .remove(&row.execution_generation)
            .unwrap_or_default();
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
            .with_run(command, run_in_background, dispatched_at),
        );
    }
    Ok(result)
}

/// Name the devices of a snapshot's tasks while they are connected.
pub(super) async fn name_devices(
    connections: &SharedConnectionMap,
    background_tasks: &mut [BackgroundTaskDto],
    command_tasks: &mut [CommandTaskDto],
) {
    let registry = connections.read().await;
    name_task_devices(background_tasks, command_tasks, |device| {
        registry
            .current_oss_server(device)
            .and_then(|host| host.model.peer.display_name.clone())
    });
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
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let conversation_ids: std::collections::BTreeSet<String> =
        rows.iter().map(|r| r.conversation_id.clone()).collect();
    let dispatch_ids: std::collections::BTreeSet<String> = rows
        .iter()
        .map(|r| r.execution_generation.clone())
        .collect();
    let mut sessions_by_id: std::collections::HashMap<
        String,
        (String, desk_diagnose_core::session::PersistedAgentSession),
    > = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.is_in(conversation_ids))
        .filter(agent_session::Column::ActorId.eq(actor))
        .all(db)
        .await?
        .into_iter()
        .filter_map(|row| {
            let session =
                desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json)
                    .ok()?;
            Some((row.conversation_id, (row.device_id, session)))
        })
        .collect();
    let missing_roots: std::collections::BTreeSet<String> = rows
        .iter()
        .filter_map(|row| {
            let (_, session) = sessions_by_id.get(&row.conversation_id)?;
            let (nav_id, _) = BackgroundServiceDto::navigation(session);
            (nav_id != row.conversation_id && !sessions_by_id.contains_key(&nav_id))
                .then_some(nav_id)
        })
        .collect();
    if !missing_roots.is_empty() {
        for root in agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.is_in(missing_roots))
            .filter(agent_session::Column::ActorId.eq(actor))
            .all(db)
            .await?
        {
            if let Ok(state) =
                desk_diagnose_core::session::PersistedAgentSession::decode_json(&root.state_json)
            {
                sessions_by_id.insert(root.conversation_id, (root.device_id, state));
            }
        }
    }
    let commands_by_dispatch: std::collections::HashMap<String, String> = outbox::Entity::find()
        .filter(outbox::Column::DispatchId.is_in(dispatch_ids))
        .all(db)
        .await?
        .into_iter()
        .filter_map(|outbox| {
            let payload = serde_json::from_str::<
                crate::capability_grant_store::CapabilityDispatchPayload,
            >(&outbox.payload_json)
            .ok()?;
            Some((
                outbox.dispatch_id,
                BackgroundServiceDto::command_summary(&payload.canonical_input_json),
            ))
        })
        .collect();
    let registry = connections.read().await;
    let mut services = Vec::with_capacity(rows.len());
    for row in rows {
        let Some((session_device_id, session)) = sessions_by_id.get(&row.conversation_id) else {
            continue;
        };
        let command = commands_by_dispatch
            .get(&row.execution_generation)
            .cloned()
            .unwrap_or_default();
        let device_name = registry
            .current_oss_server(&row.target_device_id)
            .and_then(|host| host.model.peer.display_name.clone());
        let (navigation_session_id, workbench_id) = BackgroundServiceDto::navigation(session);
        let (navigation_conversation_id, navigation_device_id) =
            if navigation_session_id == row.conversation_id {
                BackgroundServiceDto::conversation_target(session, session_device_id)
            } else {
                sessions_by_id
                    .get(&navigation_session_id)
                    .map(|(root_device, state)| {
                        BackgroundServiceDto::conversation_target(state, root_device)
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
        let schema = Schema::new(db.get_database_backend());
        for statement in [
            schema.entity_table(task::Entity),
            schema.entity_table(crate::entity::agent_capability_dispatch_outbox::Entity),
        ] {
            db.execute(&statement).await.unwrap();
        }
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

    /// A command task carries the command line recorded with its dispatch,
    /// owner secrets as their placeholders, and each task the name of its
    /// device while connected.
    #[actix_web::test]
    async fn command_tasks_carry_the_recorded_command_and_the_device_name() {
        use crate::entity::agent_capability_dispatch_outbox as outbox;
        use desk_agent_protocol::{
            capability_grant::CapabilityRiskTier, capability_provider::CapabilityEffect,
        };
        use sea_orm::{ActiveModelTrait, Set};
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let now = desk_agent_data_store::datetime::utc_now();
        let store = crate::agent_exec_store::SignalAgentExecStore::new(db.clone());
        for (id, device) in [("service", "device-1"), ("gone", "device-2")] {
            store
                .create(
                    id,
                    &format!("{id}-generation"),
                    "run",
                    id,
                    "host",
                    device,
                    now,
                )
                .await
                .unwrap();
        }
        let command = r#"curl -H "Authorization: <secret:api-token>" https://example.test"#;
        let canonical_input_json =
            serde_json::json!({ "command": command, "shell": "bash" }).to_string();
        let payload = crate::capability_grant_store::CapabilityDispatchPayload {
            authorization: None,
            observed_authority:
                desk_diagnose_core::provider_preflight::ObservedCapabilityAuthority {
                    target_session_id: None,
                    envelope_ids: vec![],
                    provider_id: "provider".into(),
                    capability_id: "command".into(),
                    tool_name: "command_run".into(),
                    tool_schema_version: 1,
                    effect: CapabilityEffect::RunCommand,
                    risk_tier: CapabilityRiskTier::R2,
                    canonical_input_sha256: "digest".into(),
                    resources: vec![],
                    operations: vec![],
                    export_destinations: vec![],
                },
            command_origin: None,
            command_receipt: None,
            command_export: None,
            command_snapshot_roots: Vec::new(),
            dispatch_id: "service-generation".into(),
            source: desk_diagnose_core::file_model_input::CallAuthority::Grant("grant".into()),
            window_digest: None,
            reservation_id: "reservation".into(),
            work_id: 1,
            call_id: "service".into(),
            generation: 1,
            input_revision: 1,
            input_watermark: 1,
            canonical_input_json,
            canonical_input_digest_sha256: "digest".into(),
            provider_id: "provider".into(),
            capability_id: "command".into(),
            tool_name: "command_run".into(),
        };
        outbox::ActiveModel {
            dispatch_id: Set("service-generation".into()),
            call_id: Set("service".into()),
            work_id: Set(1),
            reservation_id: Set("reservation".into()),
            generation: Set(1),
            state: Set("sending".into()),
            payload_json: Set(serde_json::to_string(&payload).unwrap()),
            payload_schema_version: Set(2),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let mut commands = list(&db, "run").await.unwrap();
        let recorded = |commands: &[CommandTaskDto], id: &str| {
            commands
                .iter()
                .find(|task| task.task_id == id)
                .map(|task| (task.command.clone(), task.device_name.clone()))
                .unwrap()
        };
        assert_eq!(recorded(&commands, "service").0, command);
        // Without its dispatch record a command has no command line.
        assert_eq!(recorded(&commands, "gone").0, "");

        let connections = SharedConnectionMap::new_oss();
        let mut host =
            crate::command_policy::tests::owner_host("host", "device-1", &["bash"], None).await;
        let mut model = host.model.as_ref().clone();
        model.peer.display_name = Some("build box".into());
        host.model = model.into();
        connections.write().await.insert("host".into(), host);
        let mut background = vec![BackgroundTaskDto {
            device_id: "device-1".into(),
            device_name: None,
            task_id: "provider-task".into(),
            call_id: "provider-call".into(),
            provider_id: "browser".into(),
            capability_id: "browser.wait".into(),
            tool_name: "browser_wait".into(),
            effect: CapabilityEffect::ReadExternal,
            state: BackgroundTaskStateDto::Running,
            progress_sequence: 0,
            supports_cancel: true,
            updated_at: now.to_rfc3339(),
            terminal_at: None,
        }];
        name_devices(&connections, &mut background, &mut commands).await;
        assert_eq!(background[0].device_name.as_deref(), Some("build box"));
        assert_eq!(
            recorded(&commands, "service").1.as_deref(),
            Some("build box")
        );
        // A device that is not connected has no known name.
        assert_eq!(recorded(&commands, "gone").1, None);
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
