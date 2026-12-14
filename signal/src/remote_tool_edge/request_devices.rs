//! Project only the current request's registered, unlocked device references.

use super::*;
use desk_diagnose_core::{
    action_turn_fence::AgentTurnFence,
    request_devices::{RequestDevice, selected_read},
    session::PersistedAgentSession,
};

fn unavailable() -> AgentError {
    error(
        AgentErrorKind::PermissionDenied,
        "Selected agent device is unavailable",
        false,
        true,
    )
}

pub(super) fn selected_read_connection(state: &ConnectionState) -> bool {
    !state.lifecycle.is_retired()
        && state
            .model
            .ai_agent_settings
            .as_ref()
            .is_some_and(|settings| settings.enabled)
}

impl SignalAiAgentTools {
    pub(super) async fn directory_for_request_device(
        &self,
        session: &PersistedAgentSession,
        target_ref: &str,
        candidate: &desk_agent_protocol::computer_use::FileDirectoryResolveParams,
    ) -> Result<
        (
            String,
            desk_agent_protocol::computer_use::FileDirectoryResolveOutput,
        ),
        AgentError,
    > {
        let (held, connection) = self.selected_connection(session, target_ref).await?;
        if !crate::computer_use_readiness::global_computer_use_readiness_cache()
            .get_fresh(&connection, jiff::Timestamp::now())
            .is_some_and(|current| {
                current.readiness.capabilities.iter().any(|item| {
                    item.capability == desk_agent_protocol::Capability::FileMetadataRead
                        && item.supported
                        && item.ready
                })
            })
        {
            return Err(unavailable());
        }
        let resolved = super::directory::resolve_candidate(
            &self.connections,
            &connection,
            &self.actor_id,
            &held.device_id,
            candidate,
        )
        .await?;
        Ok((held.device_id, resolved))
    }

    pub(super) async fn selected_connection(
        &self,
        session: &PersistedAgentSession,
        reference: &str,
    ) -> Result<(AgentTurnFence, String), AgentError> {
        if (!self.target_device_id.is_empty() && self.target_device_id != session.device_id)
            || !session.has_admitted_agent_input()
            || session.actor_id != self.actor_id
            || session.conversation_id != self.run_id
            || session.current_turn_id.as_deref() != Some(self.turn_id.as_str())
        {
            return Err(unavailable());
        }
        crate::issue_connections::check_work_on(
            &self.db,
            session,
            true,
            jiff::Timestamp::now().as_millisecond(),
        )
        .await
        .map_err(|error| error.into_agent_error())?;
        let target = session
            .agent_request_device(reference)
            .ok_or_else(unavailable)?;
        let held = AgentTurnFence::for_device(session, &target.device_id)
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        if !desk_agent_data_store::device_roster::permits_current_target(
            &self.db,
            session,
            &held.device_id,
        )
        .await
        .map_err(|error| error.into_agent_error())?
        {
            return Err(unavailable());
        }
        let connection_id = self
            .connections
            .read()
            .await
            .current_oss_server(&target.device_id)
            .filter(|state| selected_read_connection(state))
            .map(|state| state.model.connection_id.clone())
            .ok_or_else(|| {
                error(
                    AgentErrorKind::TargetOffline,
                    "Selected agent device is offline or disabled",
                    true,
                    true,
                )
            })?;
        Ok((held, connection_id))
    }

    pub(super) async fn command_policy_for_request_device(
        &self,
        session: &PersistedAgentSession,
        target_ref: &str,
    ) -> Result<desk_diagnose_core::command_confirmation::CommandPolicyContext, AgentError> {
        let (held, connection_id) = self.selected_connection(session, target_ref).await?;
        if crate::agent_run_event_store::eligible_request_device_ids(
            &self.db,
            std::slice::from_ref(&held.device_id),
        )
        .await?
        .is_empty()
        {
            return Err(unavailable());
        }
        let readiness = crate::computer_use_readiness::global_computer_use_readiness_cache()
            .get_fresh(&connection_id, jiff::Timestamp::now())
            .ok_or_else(unavailable)?;
        if !readiness.readiness.capabilities.iter().any(|item| {
            item.capability == desk_agent_protocol::Capability::ShellExecConfirmed
                && item.supported
                && item.ready
        }) {
            return Err(unavailable());
        }
        let policy = crate::command_policy::current(
            &self.db,
            self.connections.as_ref(),
            &connection_id,
            &self.actor_id,
            session,
            u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| unavailable())?,
        )
        .await?;
        if policy.target_device_id != held.device_id {
            return Err(unavailable());
        }
        Ok(policy)
    }

    // Stop on a changed lease or version without decoding a session per poll.
    async fn wait_for_ui_handoff(&self, session: &PersistedAgentSession) {
        use sea_orm::QuerySelect;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let current = agent_session::Entity::find()
                .select_only()
                .column(agent_session::Column::Id)
                .filter(agent_session::Column::ConversationId.eq(&session.conversation_id))
                .filter(agent_session::Column::Version.eq(session.version))
                .filter(agent_session::Column::LeaseToken.eq(session.lease_token as i64))
                .filter(
                    agent_session::Column::LeaseDeadline
                        .gt(desk_agent_data_store::datetime::utc_now()),
                )
                .into_tuple::<i64>()
                .one(&self.db)
                .await;
            if !matches!(current, Ok(Some(_))) {
                return;
            }
        }
    }

    pub(super) async fn read_request_device(
        &self,
        session: &PersistedAgentSession,
        call: &ToolCall,
    ) -> Result<ReadOutcome, AgentError> {
        let (reference, native_call) = selected_read(call)?;
        if !self.original_input.get().is_some_and(|input| {
            !session.device_id.is_empty() || input.selection.is_selectable_input()
        }) {
            return Err(unavailable());
        }
        let (held, connection_id) = self.selected_connection(session, &reference).await?;
        let readiness_revision =
            crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(&connection_id, jiff::Timestamp::now())
                .map(|current| current.readiness.revision)
                .ok_or_else(unavailable)?;
        let now_unix_ms =
            u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| unavailable())?;
        if !desk_diagnose_core::request_devices::require_current_read_target(
            session,
            &native_call,
            &desk_diagnose_core::request_devices::SelectedDeviceTarget {
                device_id: held.device_id.clone(),
                target_ref: reference,
                connection_id: connection_id.clone(),
                readiness_revision,
            },
            now_unix_ms,
        )? {
            if let desk_diagnose_core::capability_grant::NoGrant::Required { input_mismatch } =
                desk_diagnose_core::capability_grant::on_no_grant(session.trigger_origin, false)
            {
                return Ok(ReadOutcome::GrantRequired { input_mismatch });
            }
            return Err(desk_diagnose_core::subagent::invalid(
                "The selected read needs current approval for this device and input",
            ));
        }

        let scoped =
            self.scoped_request_device(held, connection_id, readiness_revision, Vec::new(), 0);
        scoped.observation.set(&native_call, self.observed(call));
        let read = scoped.read_outcome(&native_call);
        let result = if desk_diagnose_core::permission_tools::desktop_wait(
            &native_call.name,
            &native_call.arguments_json,
        ) {
            tokio::select! {
                result=read=>result,
                ()=desk_diagnose_core::future::boxed(||self.wait_for_ui_handoff(session))=>return Err(unavailable()),
            }
        } else {
            read.await
        };
        let (output, ok) = match result {
            Ok(ReadOutcome::Completed {
                output,
                ok,
                event_id: None,
                data_envelope: None,
                background_task: None,
            }) => (output, ok),
            Err(error) => (
                desk_diagnose_core::model_input::error_output(&call.name, &error),
                false,
            ),
            Ok(ReadOutcome::GrantRequired { input_mismatch }) => {
                return Ok(ReadOutcome::GrantRequired { input_mismatch });
            }
            Ok(ReadOutcome::ReviewDenied { reason }) => {
                return Ok(ReadOutcome::ReviewDenied { reason });
            }
            Ok(_) => return Err(unavailable()),
        };
        let data_envelope = scoped.read_data_envelope(&native_call, &output)?;
        Ok(ReadOutcome::Completed {
            output,
            ok,
            event_id: None,
            data_envelope,
            background_task: None,
        })
    }

    pub(super) async fn execute_request_device_command(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
        policy: &desk_diagnose_core::command_confirmation::CommandPolicyContext,
        authority: &desk_diagnose_core::command_confirmation::CommandAuthority,
    ) -> Result<ExecOutcome, AgentError> {
        let held = ctx
            .agent_turn_fence
            .as_ref()
            .filter(|held| held.device_id == policy.target_device_id)
            .ok_or_else(unavailable)?;
        let connection_id = self
            .connections
            .read()
            .await
            .current_oss_server(&held.device_id)
            .filter(|state| selected_read_connection(state))
            .map(|state| state.model.connection_id.clone())
            .ok_or_else(unavailable)?;
        let readiness = crate::computer_use_readiness::global_computer_use_readiness_cache()
            .get_fresh(&connection_id, jiff::Timestamp::now())
            .ok_or_else(unavailable)?;
        let scoped = self.scoped_request_device(
            held.clone(),
            connection_id,
            readiness.readiness.revision,
            policy.available_shells.clone(),
            policy.max_runtime_ms,
        );
        scoped.observe_tool_input(call, self.observed(call));
        scoped
            .authorize_and_execute_command(call, ctx, Some(authority))
            .await
    }

    pub(super) async fn execute_selected_action(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        let (reference, native) = desk_diagnose_core::request_devices::split_device_call(call)?;
        let session = self.authoritative_session().await?;
        let (held, connection) = self.selected_connection(&session, &reference).await?;
        if ctx.agent_turn_fence.as_ref() != Some(&held) {
            return Err(unavailable());
        }
        let current = crate::computer_use_readiness::global_computer_use_readiness_cache()
            .get_fresh(&connection, jiff::Timestamp::now())
            .ok_or_else(unavailable)?;
        let browser =
            desk_diagnose_core::ai_agent::browser_surface_context(Some(&current.readiness));
        let mut scoped =
            self.scoped_request_device(held, connection, current.readiness.revision, Vec::new(), 0);
        let state = Arc::get_mut(&mut scoped.0).expect("configure selected browser before sharing");
        state.selected_browser_surface = browser;
        scoped.observe_tool_input(&native, self.observed(call));
        scoped.confirm_and_exec(&native, ctx).await
    }

    fn scoped_request_device(
        &self,
        held: AgentTurnFence,
        connection_id: String,
        readiness_revision: u64,
        available_exec_shells: Vec<String>,
        max_command_runtime_ms: u32,
    ) -> Self {
        let mut scoped = Self::new(
            self.db.clone(),
            self.provider_registry.clone(),
            self.connections.clone(),
            self.pending.clone(),
            connection_id,
            held.device_id.clone(),
            self.actor_id.clone(),
            self.model_provider.clone(),
            self.model_name.clone(),
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            None,
            self.current_user_message.clone(),
            self.run_id.clone(),
            self.turn_id.clone(),
            self.policy_revision,
            readiness_revision,
            available_exec_shells,
            max_command_runtime_ms,
        )
        .with_model_egress_policy(self.model_egress_policy.clone());
        let state = Arc::get_mut(&mut scoped.0).expect("configure selected device before sharing");
        state.storage_device_id = self.storage_device_id.clone();
        state.selected_device_fence = Some(held);
        if let Some(original) = self.original_input.get() {
            state.original_input = OnceLock::from(original.clone());
        }
        state.timeout = self.timeout;
        scoped
    }

    pub(super) async fn current_request_devices(
        &self,
        session: &PersistedAgentSession,
    ) -> Result<Vec<RequestDevice>, AgentError> {
        if !session.has_admitted_agent_input()
            || session.actor_id != self.actor_id
            || session.actor_id != crate::control_authorizer::SINGLE_ACCOUNT_USER_ID.to_string()
            || session.conversation_id != self.run_id
        {
            return Err(unavailable());
        }
        match crate::issue_connections::check_work_on(
            &self.db,
            session,
            true,
            jiff::Timestamp::now().as_millisecond(),
        )
        .await
        {
            Ok(()) => {}
            Err(desk_agent_data_store::AgentStoreError::Inaccessible) => return Ok(vec![]),
            Err(error) => return Err(error.into_agent_error()),
        }
        let selected =
            desk_agent_data_store::device_roster::current_request_devices(&self.db, session)
                .await
                .map_err(|error| error.into_agent_error())?;
        let mut devices = request_device_catalogue(&self.db, &self.connections, &selected).await?;
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        let now = jiff::Timestamp::now().as_millisecond().max(0) as u64;
        for device in &mut devices {
            if let Some(target) = &device.read_target
                && session
                    .permission_requests
                    .iter()
                    .any(|request| request.selected_device_id() == Some(target.device_id.as_str()))
            {
                let grants = desk_diagnose_core::future::boxed(|| {
                    store.list_for_subject(&self.run_id, &self.actor_id, &target.device_id)
                })
                .await
                .map_err(|_| unavailable())?;
                device.approved_read_tools =
                    desk_diagnose_core::request_devices::approved_read_tools(
                        session, target, &grants, now,
                    );
            }
        }
        Ok(devices)
    }
}

pub(crate) async fn request_device_catalogue(
    db: &DatabaseConnection,
    connections: &SharedConnectionMap,
    selected: &[String],
) -> Result<Vec<RequestDevice>, AgentError> {
    let eligible = crate::agent_run_event_store::eligible_request_device_ids(db, selected).await?;
    let connections = connections.read().await;
    let now = jiff::Timestamp::now();
    let readiness = crate::computer_use_readiness::global_computer_use_readiness_cache();
    Ok(selected
        .iter()
        .filter(|id| eligible.contains(*id))
        .filter_map(|id| {
            let connection = connections
                .current_oss_server(id)
                .filter(|state| !state.lifecycle.is_retired());
            if connection.is_some_and(|state| {
                !state
                    .model
                    .ai_agent_settings
                    .as_ref()
                    .is_some_and(|settings| settings.enabled)
            }) {
                return None;
            }
            let current =
                connection.and_then(|state| readiness.get_fresh(&state.model.connection_id, now));
            let ready_capabilities = current
                .as_ref()
                .into_iter()
                .flat_map(|current| &current.readiness.capabilities)
                .filter(|item| item.supported && item.ready)
                .map(|item| item.capability)
                .collect();
            Some(RequestDevice {
                native_readiness: current.as_ref().map(|record| record.readiness.clone()),
                read_target: connection.zip(current.as_ref()).map(|(state, current)| {
                    desk_diagnose_core::request_devices::SelectedDeviceTarget {
                        device_id: id.clone(),
                        target_ref: id.clone(),
                        connection_id: state.model.connection_id.clone(),
                        readiness_revision: current.readiness.revision,
                    }
                }),
                ready_provider_ids: current
                    .as_ref()
                    .and_then(|current| {
                        desk_diagnose_core::request_devices::ready_provider_ids(&current.readiness)
                            .ok()
                    })
                    .unwrap_or_default(),
                approved_read_tools: Vec::new(),
                target_ref: id.clone(),
                name: connection.and_then(|state| state.model.peer.display_name.clone()),
                platform: connection.and_then(|state| {
                    use desk_signal_facade::model::os::OperationSystemEnum::*;
                    match state.model.peer.operation_system {
                        Windows => Some("Windows"),
                        Linux => Some("Linux"),
                        Mac => Some("macOS"),
                        Android => Some("Android"),
                        Ios => Some("iOS"),
                        _ => None,
                    }
                }),
                online: connection.is_some(),
                ready_capabilities,
            })
        })
        .collect())
}
