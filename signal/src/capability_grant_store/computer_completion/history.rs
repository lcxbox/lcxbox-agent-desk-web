//! Retain only an authenticated native send result after the original writes.
//! Original transport, row subjects and exact JSON are selected again before
//! the final history quota phase; no execution or delivery is replayed here.

use super::*;

pub(super) async fn capture_on(
    txn: &DatabaseTransaction,
    generation: &str,
    original_outbox: &agent_capability_dispatch_outbox::Model,
    original_work: &agent_action_item::Model,
    original_binding: &ComputerBinding,
    expected: &Record,
) -> Result<(), DbErr> {
    if original_binding.origin.turn_fence.actor_id
        != crate::control_authorizer::SINGLE_ACCOUNT_USER_ID.to_string()
    {
        return Ok(());
    }
    let computer_original = original_on(txn, generation).await?;
    let (outbox, work, payload) = computer_original.as_ref();
    if work.id != original_work.id
        || work.actor_id != original_work.actor_id
        || work.conversation_id != original_work.conversation_id
        || work.turn_id != original_work.turn_id
        || work.tool_call_id != original_work.tool_call_id
        || work.target_device_id != original_work.target_device_id
        || work.payload_json != original_work.payload_json
        || work.dispatch_intent_at != original_work.dispatch_intent_at
        || outbox.id != original_outbox.id
        || outbox.payload_json != original_outbox.payload_json
        || outbox.computer_binding_json != original_outbox.computer_binding_json
        || work.result_json.as_deref()
            != Some(
                serde_json::to_string(expected)
                    .map_err(|_| invalid())?
                    .as_str(),
            )
    {
        return Err(invalid());
    }
    let frozen = binding(outbox, work, payload)?;
    if frozen.as_ref() != original_binding {
        return Err(invalid());
    }
    let fence = &frozen.origin.turn_fence;
    let parent = crate::agent_subagent_store::root_of_on(txn, &fence.conversation_id).await?;
    let root = parent.as_deref().unwrap_or(fence.conversation_id.as_str());
    if let Some(scope) =
        crate::agent_data_store::native_scope_on(txn, &fence.actor_id, &fence.device_id, root)
            .await?
    {
        scope.capture_on(txn).await?;
    }
    Ok(())
}
