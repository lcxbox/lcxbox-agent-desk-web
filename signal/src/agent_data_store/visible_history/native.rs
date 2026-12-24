//! Frozen retention constraints for accepted conversation content.
use super::*;
use desk_diagnose_core::ai_agent::{
    source::derive_visible_text_policy,
    source_registry::{RegisteredSourceContract, is_native_output_policy_source},
};
mod inputs;

use desk_agent_data_store::history_window::RetainedSources;

/// Resolve copy policy from the authenticated original input snapshot.
pub(crate) fn resolve_policy_on<'a>(
    db: &'a DatabaseTransaction,
    root: &'a ArchivedAgentOutput,
    now: u64,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<Option<RetainedSources>, AgentStoreError>>
            + Send
            + 'a,
    >,
> {
    desk_diagnose_core::future::send_phase(|| async move {
        let sources = root.sources.input_snapshot.policy_sources();
        let registration = &root.input_policies;
        let reads = super::super::native_export::load_owner_history_set_on(db, root).await?;
        let mut policies = std::collections::BTreeSet::new();
        let mut roots = BTreeMap::new();
        let mut read_inputs = BTreeMap::new();
        for read in &reads {
            let Some(policy) = read.snapshot_policy() else {
                return Ok(None);
            };
            policies.insert(policy.clone());
            read_inputs.insert(
                read.input_envelope().envelope_id.clone(),
                read.input_envelope(),
            );
            for source in &read.usage().roots {
                roots.insert(
                    (source.source_id.clone(), source.source_revision),
                    source.clone(),
                );
            }
        }
        for source in &sources {
            if let Some(read) = read_inputs.get(source.envelope_id())
                && source.as_full() != Some(*read)
            {
                return Err(AgentStoreError::Inaccessible);
            }
        }
        {
            let native_sources: Vec<_> = sources
                .iter()
                .zip(&registration.leaves)
                .filter_map(|(source, _)| {
                    (!read_inputs.contains_key(source.envelope_id())
                        && is_native_output_policy_source(source))
                    .then_some(*source)
                })
                .collect();
            let heads = desk_agent_data_store::output_store::find_heads_by_entries_on(
                db,
                &root.source_set.consumer_conversation_id,
                &native_sources,
            )
            .await?;
            for head in heads {
                // A parent's retention was decided when it was accepted and stays final.
                let head = head.ok_or(AgentStoreError::Inaccessible)?;
                if head.actor_id != root.source_set.actor_id {
                    return Err(AgentStoreError::Inaccessible);
                }
                let summary = head.summary()?;
                let Some(policy) = summary.retained_policy else {
                    return Ok(None);
                };
                policies.insert(policy);
                for source in summary.retained_roots {
                    roots.insert((source.source_id.clone(), source.source_revision), source);
                }
            }
        }
        for (source, leaf) in sources.into_iter().zip(&registration.leaves) {
            if read_inputs.contains_key(source.envelope_id())
                || is_native_output_policy_source(source)
            {
                continue;
            }
            let Some(source) = source.as_full() else {
                return Ok(None);
            };
            let Some(leaf) = leaf else {
                return Ok(None);
            };
            if leaf.contract == RegisteredSourceContract::ConversationSnapshot {
                // Locators support citations only. A missing preparation record
                // cannot withdraw content already saved in this conversation.
                match super::super::projection::load_conversation_snapshot_on(
                    db,
                    &root.source_set.actor_id,
                    &root.source_set.consumer_conversation_id,
                    &root.source_set.source_device_ref,
                    source,
                )
                .await
                {
                    Ok(read) => {
                        for source in &read.proof.usage.roots {
                            roots.insert(
                                (source.source_id.clone(), source.source_revision),
                                source.clone(),
                            );
                        }
                    }
                    Err(AgentStoreError::Backend(error)) => return Err(error.into()),
                    Err(_) => {}
                }
            }
            if leaf.contract == RegisteredSourceContract::OwnerText {
                let Some(policy) = inputs::owner_text_on(db, root, source).await? else {
                    return Ok(None);
                };
                policies.insert(policy);
            } else if leaf.contract == RegisteredSourceContract::PublishedTaskInput {
                let Some(policy) = inputs::published_on(db, root, source, now).await? else {
                    return Ok(None);
                };
                policies.insert(policy);
            } else {
                if leaf.contract == RegisteredSourceContract::AuthoredSkill
                    && !desk_agent_data_store::skill_store::proposals::owns_authored_version_on(
                        db,
                        &root.source_set.actor_id,
                        source,
                    )
                    .await?
                {
                    return Ok(None);
                }
                let policy = registration
                    .policy(leaf)
                    .ok_or(AgentStoreError::Inaccessible)?;
                policies.insert(policy.clone());
            }
        }
        // Stored text repeated by the inputs counts with its embedded proof;
        // a missing, foreign or expired proof leaves the answer unretained.
        let snapshot = &root.sources.input_snapshot;
        for (index, stored) in snapshot.stored_roots.iter().enumerate() {
            let authored = registration
                .stored_leaves
                .get(index)
                .and_then(Option::as_ref)
                .is_some_and(|leaf| leaf.contract == RegisteredSourceContract::AuthoredSkill);
            if authored
                && !desk_agent_data_store::skill_store::proposals::owns_authored_version_on(
                    db,
                    &root.source_set.actor_id,
                    &stored.label,
                )
                .await?
            {
                return Ok(None);
            }
            let Some(policy) = registration.stored_root_policy(
                snapshot,
                index,
                &root.source_set.actor_id,
                Some(now),
            ) else {
                return Ok(None);
            };
            policies.insert(policy.clone());
            for source in stored.proof.iter().flat_map(|proof| proof.retained_roots()) {
                roots.insert(
                    (source.source_id.clone(), source.source_revision),
                    source.clone(),
                );
            }
        }
        if policies.is_empty() {
            return Ok(None);
        }
        let policy = derive_visible_text_policy(
            &policies.into_iter().collect::<Vec<_>>(),
            root.source_set.context.policy_revision,
        )
        .map_err(AgentStoreError::Invalid)?;
        Ok(Some(RetainedSources {
            policy,
            read_roots: roots.into_values().collect(),
        }))
    })
}

/// Citation identities come from actual consumed inputs. Whole-answer copy
/// permission is a separate decision and does not withdraw an observed locator.
pub(crate) fn citation_roots_on<'a, C: sea_orm::ConnectionTrait>(
    db: &'a C,
    output: &'a ArchivedAgentOutput,
) -> impl std::future::Future<
    Output = Result<Vec<desk_diagnose_core::ai_agent::seam::AgentReadRoot>, AgentStoreError>,
> + Send
+ 'a {
    desk_diagnose_core::future::send_phase(|| async move {
        let mut roots = BTreeMap::new();
        for read in super::super::native_export::load_owner_history_set_on(db, output).await? {
            for source in read.usage().roots.iter() {
                roots.insert(
                    (source.source_id.clone(), source.source_revision),
                    source.clone(),
                );
            }
        }
        let policy_sources = output.sources.input_snapshot.policy_sources();
        {
            let native_sources: Vec<_> = policy_sources
                .iter()
                .copied()
                .filter(|source| is_native_output_policy_source(source))
                .collect();
            let heads = desk_agent_data_store::output_store::find_heads_by_entries_on(
                db,
                &output.source_set.consumer_conversation_id,
                &native_sources,
            )
            .await?;
            for head in heads.into_iter().flatten() {
                if head.actor_id != output.source_set.actor_id {
                    return Err(AgentStoreError::Inaccessible);
                }
                for source in head.summary()?.retained_roots {
                    roots.insert((source.source_id.clone(), source.source_revision), source);
                }
            }
        }
        for source in policy_sources {
            let Some(source) = source.as_full() else {
                continue;
            };
            if source.provenance.source_provider_id == "agent-conversation-snapshot" {
                match super::super::projection::load_conversation_snapshot_on(
                    db,
                    &output.source_set.actor_id,
                    &output.source_set.consumer_conversation_id,
                    &output.source_set.source_device_ref,
                    source,
                )
                .await
                {
                    Ok(read) => {
                        for source in &read.proof.usage.roots {
                            roots.insert(
                                (source.source_id.clone(), source.source_revision),
                                source.clone(),
                            );
                        }
                    }
                    Err(AgentStoreError::Backend(error)) => return Err(error.into()),
                    Err(_) => {}
                }
            }
        }
        Ok(roots.into_values().collect())
    })
}
