//! Reuse the original context selection for tool-free completion interpretation.

use super::computer_background::bound;
use super::computer_binding::original_on;
use super::*;
use desk_agent_protocol::data_lineage::DestinationIdentity;
use desk_diagnose_core::{model_egress::ModelEgressPolicy, session::WorkKind};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ComputerExportContext {
    schema_version: u16,
    pub destination: DestinationIdentity,
    pub selected_source_tools: BTreeSet<String>,
    pub export_authorization_id: String,
    context: Box<desk_diagnose_core::command_completion::CommandSessionContext>,
    captured_at_unix_ms: u64,
    /// End of the export window. `None` only for a background command that
    /// has not settled: its window opens at its first terminal time, together
    /// with the window of its result origin.
    expires_at_unix_ms: Option<u64>,
}

fn invalid() -> DbErr {
    DbErr::Custom("original completion model authorization is unavailable".into())
}

impl ComputerExportContext {
    pub(crate) fn capture_command(
        policy: &ModelEgressPolicy,
        session: &PersistedAgentSession,
        completion: &desk_diagnose_core::command_completion::CommandCompletionContext,
    ) -> Result<Self, DbErr> {
        match completion.expires_at_unix_ms {
            Some(_) => completion
                .check(session, &policy.destination, completion.captured_at_unix_ms)
                .map_err(|_| invalid())?,
            // A background command has no window before it settles; the
            // recipient and context it is frozen with must still be current.
            None => {
                completion.validate().map_err(|_| invalid())?;
                if !desk_diagnose_core::model_egress::same_recipient(
                    &completion.destination,
                    &policy.destination,
                ) || *completion.context
                    != *desk_diagnose_core::command_completion::session_context(session)
                {
                    return Err(invalid());
                }
            }
        }
        let value = Self {
            schema_version: 1,
            destination: policy.destination.clone(),
            selected_source_tools: [desk_diagnose_core::command_confirmation::COMMAND_TOOL.into()]
                .into_iter()
                .collect(),
            export_authorization_id: policy.export_authorization_id.clone(),
            context: desk_diagnose_core::command_completion::session_context(session),
            captured_at_unix_ms: completion.captured_at_unix_ms,
            expires_at_unix_ms: completion.expires_at_unix_ms,
        };
        if !policy
            .selected_source_tools
            .contains(desk_diagnose_core::command_confirmation::COMMAND_TOOL)
        {
            return Err(invalid());
        }
        value.validate()?;
        Ok(value)
    }

    pub(crate) fn capture(
        policy: &ModelEgressPolicy,
        session: &PersistedAgentSession,
        captured_at: i64,
    ) -> Result<Self, DbErr> {
        let now = u64::try_from(captured_at).map_err(|_| invalid())?;
        let mut expires_at = now.saturating_add(5 * 60 * 1000);
        for attachment in &session.context_attachments {
            attachment.validate().map_err(|_| invalid())?;
            if attachment.is_active_at(now) {
                expires_at = expires_at.min(attachment.expires_at_unix_ms);
            }
        }
        if let Some(expiry) = &session.scope_snapshot.expires_at {
            let expiry = desk_utils::datetime::parse_rfc3339(expiry)
                .map(desk_utils::datetime::unix_millis)
                .map_err(|_| invalid())?;
            expires_at = expires_at.min(u64::try_from(expiry).map_err(|_| invalid())?);
        }
        let context = Self {
            schema_version: 1,
            destination: policy.destination.clone(),
            selected_source_tools: policy.selected_source_tools.clone(),
            export_authorization_id: policy.export_authorization_id.clone(),
            context: desk_diagnose_core::command_completion::session_context(session),
            captured_at_unix_ms: now,
            expires_at_unix_ms: Some(expires_at),
        };
        context.validate()?;
        if expires_at <= now {
            return Err(invalid());
        }
        Ok(context)
    }

    /// Open the export window of a background command with the same end as
    /// its result origin's notification window. A set window is unchanged.
    pub(crate) fn open_notification_window(&mut self, expires_at_unix_ms: Option<u64>) {
        if self.expires_at_unix_ms.is_none() {
            self.expires_at_unix_ms = expires_at_unix_ms;
        }
    }

    pub(super) fn validate(&self) -> Result<(), DbErr> {
        self.destination.validate().map_err(|_| invalid())?;
        if self.schema_version != 1
            || self.captured_at_unix_ms == 0
            || self
                .expires_at_unix_ms
                .is_some_and(|expires| expires <= self.captured_at_unix_ms)
            || self.export_authorization_id.is_empty()
            || self.export_authorization_id.len() > 256
            || self.export_authorization_id.chars().any(char::is_control)
            || self.selected_source_tools.len() > 128
            || self.selected_source_tools.iter().any(|name| {
                name.is_empty() || name.len() > 128 || name.chars().any(char::is_control)
            })
        {
            return Err(invalid());
        }
        Ok(())
    }
}

impl SignalCapabilityGrantStore {
    pub(crate) async fn completion_export(
        &self,
        session: &PersistedAgentSession,
        event_id: &str,
        destination: &DestinationIdentity,
    ) -> Result<ComputerExportContext, DbErr> {
        let pending = session
            .pending_auto_triggers
            .iter()
            .find(|p| p.event_id == event_id)
            .ok_or_else(invalid)?;
        if pending.kind == WorkKind::ComputerAction {
            return self
                .computer_completion_export(session, event_id, destination)
                .await;
        }
        if pending.kind != WorkKind::AgentExec || pending.chain_id != session.chain_id {
            return Err(invalid());
        }
        let task = crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
            .find_by_generation(&pending.execution_id)
            .await
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        let txn = self.db.begin().await?;
        let result = async {
            let computer_original = original_on(&txn, &pending.execution_id).await?;
            let (_, work, payload) = computer_original.as_ref();
            let origin = payload.command_origin.as_ref().ok_or_else(invalid)?;
            origin.validate().map_err(|_| invalid())?;
            let export = payload.command_export.clone().ok_or_else(invalid)?;
            export.validate()?;
            if let Some(completion) = &origin.command_completion {
                completion
                    .check(
                        session,
                        destination,
                        u64::try_from(jiff::Timestamp::now().as_millisecond())
                            .map_err(|_| invalid())?,
                    )
                    .map_err(|_| invalid())?;
                if export.captured_at_unix_ms != completion.captured_at_unix_ms
                    || export.expires_at_unix_ms != completion.expires_at_unix_ms
                    || export.context != completion.context
                {
                    return Err(invalid());
                }
            }
            let grant = agent_capability_grant::Entity::find()
                .filter(agent_capability_grant::Column::GrantId.eq(payload.require_grant()?))
                .one(&txn)
                .await?
                .ok_or_else(invalid)?;
            if grant.status != GRANT_STATUS_ACTIVE {
                return Err(invalid());
            }
            let receipt = payload.command_receipt.as_ref().ok_or_else(invalid)?;
            let output = desk_diagnose_core::seam::ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::agent_exec_store::output_format(&task),
                content: task.result_text.clone().ok_or_else(invalid)?,
                image_data_url: None,
                document_preview: None,
            };
            receipt
                .validate_for(
                    origin,
                    desk_diagnose_core::session::ActionIdentity::agent_exec(
                        task.id,
                        &task.exec_request_id,
                        &task.execution_generation,
                    ),
                    1,
                    &output,
                )
                .map_err(|_| invalid())?;
            let now =
                u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| invalid())?;
            if task.id != pending.work_id
                || task.event_id != event_id
                || task.status != crate::agent_exec_store::STATUS_DONE
                || task.conversation_id != session.conversation_id
                || task.exec_request_id != payload.call_id
                || task.tool_call_id != pending.tool_call_id
                || work.conversation_id != session.conversation_id
                || work.actor_id != session.actor_id
                || !session.admits_agent_device(&work.target_device_id)
                || origin.turn_fence.conversation_id != session.conversation_id
                || origin.turn_fence.actor_id != session.actor_id
                || origin.turn_fence.device_id != work.target_device_id
                || origin.turn_fence.input_revision != session.input_revision
                || origin.tool_call_id != task.tool_call_id
                || origin.tool_name != desk_diagnose_core::command_confirmation::COMMAND_TOOL
                || !desk_diagnose_core::model_egress::same_recipient(
                    &export.destination,
                    destination,
                )
                || export
                    .expires_at_unix_ms
                    .is_none_or(|expires| expires <= now)
                || now < export.captured_at_unix_ms
                || export.context
                    != desk_diagnose_core::command_completion::session_context(session)
                || !export.selected_source_tools.contains(&origin.tool_name)
                || !session.conversation.iter().any(|message| {
                    message.message_id == event_id
                        && message.tool_call_id.as_deref() == Some(task.tool_call_id.as_str())
                        && desk_diagnose_core::conversation_attachment::delivery::matches_original(
                            message,
                            &output.content,
                            Some(&receipt.envelope),
                        )
                })
            {
                return Err(invalid());
            }
            Ok(export)
        }
        .await;
        txn.rollback().await?;
        result
    }

    /// Validate the persisted original completion, never synthesize export
    /// authority from a write grant or names found in a model conversation.
    pub(crate) async fn computer_completion_export(
        &self,
        session: &PersistedAgentSession,
        event_id: &str,
        destination: &DestinationIdentity,
    ) -> Result<ComputerExportContext, DbErr> {
        let pending = session
            .pending_auto_triggers
            .iter()
            .find(|pending| pending.event_id == event_id)
            .ok_or_else(invalid)?;
        if pending.kind != WorkKind::ComputerAction || pending.chain_id != session.chain_id {
            return Err(invalid());
        }
        let txn = self.db.begin().await?;
        let result = async {
            let computer_original = original_on(&txn, &pending.execution_id).await?;
            let (outbox, work, payload) = computer_original.as_ref();
            let binding = bound(outbox, work, payload)?;
            if work.id != pending.work_id
                || work.conversation_id != session.conversation_id
                || work.actor_id != session.actor_id
                || !super::computer_binding::admits_work(session, work)?
                || work.completion_event_id != pending.event_id
                || binding.origin.tool_call_id != pending.tool_call_id
                || binding.origin.turn_fence.input_revision != session.input_revision
                || binding
                    .execution
                    .as_ref()
                    .is_none_or(|execution| execution.chain_id != session.chain_id)
            {
                return Err(invalid());
            }
            let export = binding.model_export.ok_or_else(invalid)?;
            export.validate()?;
            let now =
                u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| invalid())?;
            if !desk_diagnose_core::model_egress::same_recipient(&export.destination, destination)
                || export
                    .expires_at_unix_ms
                    .is_none_or(|expires| expires <= now)
                || now < export.captured_at_unix_ms
                || export.context
                    != desk_diagnose_core::command_completion::session_context(session)
                || !export
                    .selected_source_tools
                    .contains(&binding.origin.tool_name)
            {
                return Err(invalid());
            }
            let original =
                super::computer_completion::terminal_result(outbox, work.clone(), payload)?
                    .ok_or_else(invalid)?;
            super::computer_delivery::validate_destination(session, &original)?;
            if !session
                .conversation
                .iter()
                .any(|message| message.message_id == pending.event_id)
            {
                return Err(invalid());
            }
            Ok(export)
        }
        .await;
        txn.rollback().await?;
        result
    }
}
