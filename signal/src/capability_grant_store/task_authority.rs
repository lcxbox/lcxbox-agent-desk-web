//! Grant scope matching against current task authority in the dispatch transaction.
use crate::config::connection::DatabaseTransaction;
use crate::entity::agent_session;
use desk_agent_protocol::capability_grant::{CapabilityGrant, CapabilityGrantIssuer};
use desk_diagnose_core::{
    capability_grant::{
        CapabilityGrantCall, match_ai_capability_grant, match_capability_grant,
        match_directory_scope_grant, match_exemption_command_grant, match_no_review_command_grant,
        match_reserved_ai_capability_grant, match_reserved_capability_grant,
        match_reserved_task_capability_grant, match_task_capability_grant,
    },
    session::{PersistedAgentSession, TriggerOrigin},
};
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter};

pub(super) async fn match_current_on(
    txn: &DatabaseTransaction,
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
    reserved: bool,
) -> Result<(), DbErr> {
    let invalid = || DbErr::Custom("capability grant is not authorized by the current run".into());
    let row = desk_diagnose_core::future::boxed(|| async {
        agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(call.run_id))
            .one(txn)
            .await
    })
    .await?;
    let session = row
        .as_ref()
        .map(|row| PersistedAgentSession::decode_json(&row.state_json).map(Box::new))
        .transpose()
        .map_err(|_| invalid())?;
    if let Some(session) = &session
        && !session.agent_role.is_main()
    {
        if session.actor_id != call.actor_id || session.input_revision != call.input_revision {
            return Err(invalid());
        }
        desk_diagnose_core::future::boxed(|| async {
            crate::agent_subagent_store::lock_child_source_on(txn, session).await
        })
        .await?;
        let current = desk_diagnose_core::future::boxed(|| async {
            crate::agent_subagent_store::check_child_action_on(txn, session).await
        })
        .await?;
        if !current {
            return Err(invalid());
        }
    }
    desk_diagnose_core::future::send_phase(|| async move {
        let fresh = session
            .as_ref()
            .is_some_and(|session| session.trigger_origin == TriggerOrigin::ScheduledTask);
        let task_grant = matches!(grant.issued_by, CapabilityGrantIssuer::ScheduledRun(_));
        if fresh || task_grant {
            if !fresh || !task_grant {
                return Err(invalid());
            }
            // Prepare/intent callers acquire task -> session locks before work/grant
            // locks. Rechecking those same held locks here observes revocation and
            // expiry without trusting provenance supplied by the grant as authority.
            let row = desk_diagnose_core::future::boxed(|| async {
                crate::schedule_store::lock_action_session(txn, call.run_id).await
            })
            .await?
            .ok_or_else(invalid)?;
            let session =
                PersistedAgentSession::decode_json(&row.state_json).map_err(|_| invalid())?;
            if session.actor_id != call.actor_id || session.device_id != call.target_device_id {
                return Err(invalid());
            }
            let current = desk_diagnose_core::future::boxed(|| async {
                crate::schedule_store::fresh_action_authority_on(txn, &session).await
            })
            .await?;
            if reserved {
                match_reserved_task_capability_grant(grant, call, current.provenance())
            } else {
                match_task_capability_grant(grant, call, current.provenance())
            }
            .map_err(|_| invalid())
        } else if matches!(grant.issued_by, CapabilityGrantIssuer::ApprovalExemption(_)) {
            // Selected only by its own call's deterministic id; the scope
            // match is the call's exact match.
            match_exemption_command_grant(grant, call, reserved).map_err(|_| invalid())
        } else if matches!(grant.issued_by, CapabilityGrantIssuer::OwnerNoReview(_)) {
            let session = session.ok_or_else(invalid)?;
            let current = desk_diagnose_core::future::boxed(|| async {
                crate::agent_approval_store::current_no_review_parent_on(txn, &session, grant).await
            })
            .await?;
            match_no_review_command_grant(grant, call, &current, reserved).map_err(|_| invalid())
        } else if let CapabilityGrantIssuer::DirectoryScope(issued) = &grant.issued_by {
            let session = session.ok_or_else(invalid)?;
            if session.actor_id != call.actor_id {
                return Err(invalid());
            }
            let subject = session
                .file_scope_subject(
                    &session.actor_id,
                    call.target_device_id,
                    &session.conversation_id,
                )
                .map_err(|_| invalid())?;
            let (rev, consent_source, _) = session
                .file_scope
                .live_approved_directory_authority(
                    &subject,
                    issued.file_scope_revision,
                    &issued.directory_request_id,
                    call.now_unix_ms,
                )
                .map_err(|_| invalid())?;
            let current = desk_agent_protocol::capability_grant::DirectoryScopeGrantProvenance {
                directory_request_id: issued.directory_request_id.clone(),
                file_scope_revision: rev,
                consent_source,
            };
            match_directory_scope_grant(grant, call, &current, reserved).map_err(|_| invalid())
        } else if matches!(grant.issued_by, CapabilityGrantIssuer::AiApproval(_)) {
            let session = session.ok_or_else(invalid)?;
            // The recorded decision binds the grant to the action device even
            // when the conversation itself has no fixed device.
            let current = desk_diagnose_core::future::boxed(|| async {
                crate::agent_approval_store::current_grant_parent_on(
                    txn,
                    &session,
                    grant,
                    call.now_unix_ms,
                )
                .await
            })
            .await?;
            if reserved {
                match_reserved_ai_capability_grant(grant, call, &current)
            } else {
                match_ai_capability_grant(grant, call, &current)
            }
            .map_err(|_| invalid())
        } else {
            if reserved {
                match_reserved_capability_grant(grant, call)
            } else {
                match_capability_grant(grant, call)
            }
            .map_err(|_| invalid())
        }
    })
    .await
}
