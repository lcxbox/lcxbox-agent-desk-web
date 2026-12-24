//! Read-only repair of optional citation metadata from the exact native answer.
//! A locator never grants body access; source resolution keeps its current gate.
use super::*;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};

pub(crate) struct CitationRepairContext<'a> {
    pub conversation_schema_version: Option<i32>,
    pub source_device_ref: Option<&'a str>,
    pub messages: &'a [ChatMessage],
}

pub(crate) fn load_on<'a, C: ConnectionTrait>(
    db: &'a C,
    actor: &'a str,
    conversation: &'a str,
    answers: &'a [(String, String, Option<String>)],
    now: u64,
    policy: &'a AgentDataPolicy,
    repair: Option<CitationRepairContext<'a>>,
) -> impl std::future::Future<
    Output = Result<
        BTreeMap<String, desk_diagnose_core::ai_agent::citation::AnswerCitations>,
        AgentStoreError,
    >,
> + Send
+ 'a {
    desk_diagnose_core::future::send_phase(|| async move {
        let labeled = answers
            .iter()
            .filter_map(|(id, _, output)| output.clone().map(|output| (id.clone(), output)))
            .collect::<Vec<_>>();
        let mut result = super::super::citations::load_on(
            db,
            actor,
            conversation,
            &labeled,
            now,
            policy.limits.conversation.citation_page_answers,
        )
        .await?;
        let missing = answers
            .iter()
            .filter(|(id, text, _)| !result.contains_key(id) && text.contains("〔来源:"))
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return Ok(result);
        }
        let owned_session: Option<Box<PersistedAgentSession>> = match &repair {
            Some(ctx) => {
                if ctx.conversation_schema_version
                    != Some(i32::from(
                        desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
                    ))
                    || ctx.source_device_ref.is_none()
                {
                    return Ok(result);
                }
                None
            }
            None => {
                let Some(row) = agent_session::Entity::find()
                    .filter(agent_session::Column::ActorId.eq(actor))
                    .filter(agent_session::Column::ConversationId.eq(conversation))
                    .filter(
                        agent_session::Column::ConversationSchemaVersion.eq(i32::from(
                            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
                        )),
                    )
                    .one(db)
                    .await?
                else {
                    return Ok(result);
                };
                let session = PersistedAgentSession::decode_boxed_json(&row.state_json)
                    .map_err(|_| AgentStoreError::Inaccessible)?;
                if session.actor_id != actor || session.conversation_id != conversation {
                    return Err(AgentStoreError::Inaccessible);
                }
                if session
                    .agent_data
                    .as_ref()
                    .is_none_or(|data| data.temporary)
                {
                    return Ok(result);
                }
                Some(session)
            }
        };
        let (messages, source_device_ref): (&[ChatMessage], &str) = match (&repair, &owned_session)
        {
            (Some(ctx), _) => (ctx.messages, ctx.source_device_ref.expect("checked above")),
            (None, Some(session)) => (
                &session.conversation,
                session
                    .agent_data
                    .as_ref()
                    .expect("checked above")
                    .source_device_ref
                    .as_str(),
            ),
            (None, None) => return Ok(result),
        };
        for (id, text, _) in missing {
            let Some(message) = messages.iter().find(|message| {
                message.message_id == *id
                    && message.text == *text
                    && message.role == ChatRole::Assistant
            }) else {
                continue;
            };
            let Some(output) = message
                .data_envelope
                .as_ref()
                .filter(|output| is_native_output_policy_source_envelope(output))
            else {
                continue;
            };
            let Some(archive) =
                super::super::output_archive::find_on(db, conversation, output).await?
            else {
                continue;
            };
            let proof = &archive.proof;
            if proof.source_set.actor_id != actor
                || proof.source_set.source_device_ref != source_device_ref
            {
                return Err(AgentStoreError::Inaccessible);
            }
            if proof
                .sources
                .evidence
                .completed_at_unix_ms
                .saturating_add(u64::from(policy.history_retention_days) * 86_400_000)
                <= now
            {
                continue;
            }
            proof
                .bind_visible_message(message)
                .map_err(AgentStoreError::Invalid)?;
            crate::model_egress_store::SignalModelEgressStore::verify_retained_output_on(
                db,
                &proof.source_set,
                &proof.sources,
                &proof.output,
            )
            .await?;
            let roots = super::native::citation_roots_on(db, proof).await?;
            result.insert(
                id.clone(),
                desk_diagnose_core::ai_agent::citation::for_answer(
                    id,
                    text,
                    &roots,
                    &policy.limits.conversation,
                ),
            );
        }
        Ok(result)
    })
}
