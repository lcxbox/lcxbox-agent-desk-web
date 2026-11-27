//! A frozen scheduled source is revalidated under its publication write fence.

use super::*;
use crate::config::connection::DatabaseTransaction;

/// A subagent of a scheduled run acts only while the run's source is live:
/// acquire its publication fence before creating new business authority.
pub(crate) async fn lock_child_source_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
) -> Result<(), DbErr> {
    let Some(identity) = session.agent_role.subagent() else {
        return Ok(());
    };
    if root_source_live_on(txn, &identity.root_conversation_id, &session.actor_id).await? {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// Owner/root/child controls precede this task fence. This records no grant and
/// cannot replace the child's own session holder or exact action authorization.
pub(crate) async fn current_scheduled_source_on(
    txn: &DatabaseTransaction,
    row: &group_row::Model,
) -> Result<Option<crate::schedule_store::CurrentDelegationSourceAuthority>, DbErr> {
    let group = decode_group(row)?;
    if !matches!(
        &group.source,
        desk_diagnose_core::subagent::DelegationSource::ScheduledOccurrence { .. }
    ) {
        return Ok(None);
    }
    let creation = decode_creation(row)?;
    let frozen = creation
        .scheduled_source
        .as_ref()
        .ok_or_else(|| invalid())?;
    if group.source_admission != SourceAdmission::Open
        || creation.new_group(None).map_err(|_| invalid())?.limits != group.limits
    {
        return Err(invalid());
    }
    let authority = desk_agent_data_store::schedule::lock_delegation_source_authority(
        txn,
        group.actor_id.parse().map_err(|_| invalid())?,
        &group.device_id,
        frozen,
    )
    .await
    .map_err(|_| invalid())?;
    if authority.provenance() != &frozen.provenance
        || authority.deadline_ms() != frozen.deadline_ms().map_err(|_| invalid())?
    {
        return Err(invalid());
    }
    Ok(Some(authority))
}
