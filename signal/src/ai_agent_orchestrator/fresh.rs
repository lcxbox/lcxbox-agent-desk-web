//! Isolated task entry using the original atomically claimed session.
use super::*;
use desk_diagnose_core::{
    schedule::definition::ScheduledTaskDefinition, session::PersistedAgentSession,
};

pub(super) struct FreshContext {
    pub definition: ScheduledTaskDefinition,
    pub initial_agent_data:
        Option<Box<desk_diagnose_core::ai_agent::data_control::AgentDataSession>>,
    pub resume_reference: Option<String>,
    /// A planning round the run's subagent updates started.
    pub updates_round: bool,
    pub creation: Option<desk_diagnose_core::subagent::creation::CreationEnvelope>,
    pub gate: std::sync::Arc<crate::ai_agent_gate::AiAgentGate>,
}

#[allow(clippy::too_many_arguments)]
pub async fn resume_fresh_task(
    connections: web::Data<SharedConnectionMap>,
    db: DatabaseConnection,
    gate: std::sync::Arc<crate::ai_agent_gate::AiAgentGate>,
    target_connection_id: String,
    node_id: &str,
    claimed: PersistedAgentSession,
    lease_seconds: u32,
) -> Result<LoopOutcome, AgentError> {
    if !gate.is_enabled()
        || claimed.conversation.is_empty()
        || !(30..=300).contains(&lease_seconds)
        || claimed.actor_id != crate::control_authorizer::SINGLE_ACCOUNT_USER_ID.to_string()
        || claimed.trigger_origin != desk_diagnose_core::session::TriggerOrigin::ScheduledTask
    {
        return Err(transport_error("invalid fresh task claim"));
    }
    let txn = crate::db::begin_write(&db, crate::entity::agent_session::Entity)
        .await
        .map_err(|_| transport_error("task storage unavailable"))?;
    let row = crate::schedule_store::lock_action_session(&txn, &claimed.conversation_id)
        .await
        .map_err(|_| transport_error("task lease changed"))?
        .ok_or_else(|| transport_error("task session missing"))?;
    let current = PersistedAgentSession::decode_json(&row.state_json)
        .map_err(|_| transport_error("invalid task session"))?;
    if current != claimed {
        return Err(transport_error("task claim changed"));
    }
    let authority = crate::schedule_store::fresh_action_authority_on(&txn, &current)
        .await
        .map_err(|_| transport_error("task authorization changed"))?;
    if authority.run().lease_owner.as_deref() != Some(node_id) {
        return Err(transport_error("task executor changed"));
    }
    let reference = authority
        .run()
        .result_ref
        .as_deref()
        .filter(|value| {
            value.starts_with("permission:")
                || value.starts_with("directory:")
                || value.starts_with("agent-context:")
        })
        .filter(|id| !id.is_empty());
    // A planning round the run's subagent updates started has its own turn.
    let updates_round = reference.is_none()
        && current.current_turn_id.as_deref().is_some_and(|turn| {
            turn.strip_prefix(current.conversation_id.as_str())
                .and_then(|rest| rest.strip_prefix("-turn-"))
                .is_some_and(|epoch| !epoch.is_empty())
        });
    let resume_reference = if updates_round {
        None
    } else if current.version == 1 {
        if current.conversation.len() != 1 || authority.run().result_ref.is_some() {
            return Err(transport_error("invalid initial task context"));
        }
        None
    } else {
        Some(
            reference
                .ok_or_else(|| transport_error("missing task approval claim"))?
                .to_owned(),
        )
    };
    let initial_agent_data = current.agent_data.clone();
    let prepared = super::scheduled::PreparedResume {
        claimed: crate::schedule_store::ClaimedContinuation {
            run: authority.run().clone(),
            session: current,
        },
        original: None,
        lease_seconds,
        permission_request_id: None,
        fresh: Some(FreshContext {
            definition: authority.definition().clone(),
            initial_agent_data,
            resume_reference,
            updates_round,
            creation: None,
            gate,
        }),
    };
    txn.commit()
        .await
        .map_err(|_| transport_error("task storage unavailable"))?;
    let ask = AiAgentAsk {
        temporary_conversation: None,
        question: claimed.conversation[0].text.clone(),
        client_message_id: claimed.conversation_id.clone(),
        locale: claimed.response_locale.clone(),
        ..Default::default()
    };
    compose_turn(
        connections,
        db,
        claimed.conversation_id,
        String::new(),
        target_connection_id,
        crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
        claimed.device_id,
        ask,
        None,
        Some(prepared),
        None,
        None,
    )
    .await?
    .ok_or_else(|| transport_error("fresh task preflight did not complete"))
}
