//! Owner secrets on the OSS host: the key from `config.toml`, the conversion
//! of owner input right after it is decoded, the per-call snapshot of a
//! conversation's secrets and the release of values for one dispatch.

use std::sync::Arc;

use desk_agent_data_store::secret_store::{self, SecretKey, SecretOrigin, SecretStoreError};
use desk_agent_protocol::ai_agent::AiAgentAsk;
use desk_agent_protocol::ai_agent::owner_question::{MAX_ANSWER_CHARS, OwnerQuestionAction};
use desk_agent_protocol::edge_exec::SecretValues;
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_diagnose_core::redaction::{ExtractError, KnownSecrets};
use desk_utils::error::DeskErrorCode;
use sea_orm::ConnectionTrait;

use crate::config::ConfigConnection;

/// The configured encryption key. The OSS host generates one on its first
/// start, so this is `None` only for a configuration without the section.
pub(crate) async fn key(db: &impl ConfigConnection) -> Option<SecretKey> {
    db.config_read().await.secret_store.secret_key()
}

/// Why an owner input was refused before anything read it. The message is
/// fixed and never carries input text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InputRefused {
    pub code: DeskErrorCode,
    pub message: &'static str,
}

impl InputRefused {
    fn new(code: DeskErrorCode, message: &'static str) -> Self {
        Self { code, message }
    }
}

fn refused(error: SecretStoreError, too_long: &'static str) -> InputRefused {
    match error {
        SecretStoreError::Extract(ExtractError::OverlappingSecrets) => InputRefused::new(
            DeskErrorCode::AI_SECRET_OVERLAP,
            "Two recognized secrets overlap; insert the secret instead",
        ),
        SecretStoreError::Extract(ExtractError::TooManySecrets) => InputRefused::new(
            DeskErrorCode::INVALID_PARAMS,
            "Too many secrets in one input",
        ),
        SecretStoreError::Extract(_) => {
            InputRefused::new(DeskErrorCode::INVALID_PARAMS, "Invalid inserted secret")
        }
        SecretStoreError::TooLong => InputRefused::new(DeskErrorCode::INVALID_PARAMS, too_long),
        SecretStoreError::Unavailable
        | SecretStoreError::NotFound
        | SecretStoreError::Backend(_) => InputRefused::new(
            DeskErrorCode::SYSTEM_ERROR,
            "Secrets could not be stored; send the input again",
        ),
    }
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// Convert an owner message submitted in `conversation` (the conversation
/// its queue identity names) in place: secrets become `<secret:REF>`
/// placeholders and are stored unbound. Returns the references this input
/// entered. Call after the size checks on the raw input and before anything
/// copies the ask.
pub(crate) async fn prepare_ask<C: ConfigConnection>(
    db: &C,
    actor: &str,
    conversation: &str,
    ask: &mut AiAgentAsk,
    question_bytes: usize,
) -> Result<Vec<String>, InputRefused> {
    let Some(key) = key(db).await else {
        if !ask.secret_inputs.is_empty() {
            return Err(InputRefused::new(
                DeskErrorCode::AI_SECRETS_DISABLED,
                "Secrets are not available on this host",
            ));
        }
        return Ok(Vec::new());
    };
    let owner_request_id = desk_agent_data_store::main_request::owner_request_id(
        actor,
        conversation,
        &ask.client_message_id,
    );
    let mut inputs = Vec::with_capacity(1 + ask.explicit_skills.len());
    inputs.push(ask.question.as_str());
    for invocation in &ask.explicit_skills {
        inputs.push(invocation.arguments.as_deref().unwrap_or(""));
    }
    let prepared = secret_store::prepare_owner_input(
        db,
        &key,
        actor,
        &SecretOrigin::Ask {
            owner_request_id: &owner_request_id,
        },
        &inputs,
        &ask.secret_inputs,
        &desk_diagnose_core::redaction::custom::installed(),
        |texts| {
            texts[0].trim().len() <= question_bytes
                && texts[1..].iter().all(|arg| {
                    arg.len() <= desk_agent_protocol::ai_agent::MAX_EXPLICIT_SKILL_ARGUMENTS_BYTES
                })
        },
        now_ms(),
    )
    .await
    .map_err(|error| {
        refused(
            error,
            "AI Agent question or skill arguments exceed the configured byte limit",
        )
    })?;
    let mut texts = prepared.texts.into_iter();
    ask.question = texts.next().expect("one converted question");
    for (invocation, text) in ask.explicit_skills.iter_mut().zip(texts) {
        if invocation.arguments.is_some() {
            invocation.arguments = Some(text);
        }
    }
    ask.secret_inputs.clear();
    Ok(prepared.entered_refs)
}

/// Convert every text answer and reply of one owner question response. The
/// raw texts already passed the answer rule; the converted texts must too.
pub(crate) async fn prepare_answer<C: ConfigConnection>(
    db: &C,
    actor: &str,
    wait_id: &str,
    client_request_id: &str,
    action: OwnerQuestionAction,
) -> Result<(OwnerQuestionAction, Vec<String>), InputRefused> {
    let Some(key) = key(db).await else {
        if !action.secret_inputs().is_empty() {
            return Err(InputRefused::new(
                DeskErrorCode::AI_SECRETS_DISABLED,
                "Secrets are not available on this host",
            ));
        }
        return Ok((action, Vec::new()));
    };
    let prepared = secret_store::prepare_owner_input(
        db,
        &key,
        actor,
        &SecretOrigin::Answer {
            actor,
            wait_id,
            client_request_id,
        },
        &action.texts(),
        action.secret_inputs(),
        &desk_diagnose_core::redaction::custom::installed(),
        |texts| {
            texts
                .iter()
                .all(|text| text.chars().count() <= MAX_ANSWER_CHARS)
        },
        now_ms(),
    )
    .await
    .map_err(|error| {
        refused(
            error,
            "provide a nonblank answer of at most 1024 characters",
        )
    })?;
    let action = action
        .with_converted_texts(prepared.texts)
        .expect("one converted text per answer text");
    Ok((action, prepared.entered_refs))
}

/// The usable secrets bound to `scope`, frozen for one turn or model call.
pub(crate) async fn known_for<C: ConfigConnection>(
    db: &C,
    owner: &str,
    scope: &str,
) -> Result<Arc<KnownSecrets>, AgentError> {
    let Some(key) = key(db).await else {
        return Ok(Arc::default());
    };
    secret_store::load_known(db, &key, owner, scope)
        .await
        .map(Arc::new)
        .map_err(|_| AgentError {
            kind: AgentErrorKind::Internal,
            message: "owner secrets could not be loaded".into(),
            retryable: true,
            safe_for_model: true,
            error_code: None,
        })
}

/// The secret scope of `conversation_id`: a subagent's root conversation,
/// otherwise the conversation itself.
pub(crate) async fn scope_of<C: ConnectionTrait>(
    db: &C,
    conversation_id: &str,
) -> Result<String, AgentError> {
    crate::agent_subagent_store::root_of_on(db, conversation_id)
        .await
        .map(|root| root.unwrap_or_else(|| conversation_id.to_owned()))
        .map_err(|_| AgentError {
            kind: AgentErrorKind::Internal,
            message: "conversation scope could not be loaded".into(),
            retryable: true,
            safe_for_model: true,
            error_code: None,
        })
}

/// The usable secrets of the scope `conversation_id` belongs to.
pub(crate) async fn known_for_conversation<C: ConfigConnection>(
    db: &C,
    owner: &str,
    conversation_id: &str,
) -> Result<Arc<KnownSecrets>, AgentError> {
    let scope = scope_of(db, conversation_id).await?;
    known_for(db, owner, &scope).await
}

/// The source records of the secrets `refs` names for a review of an action
/// in `session`: the owner message or settled answer that entered each one,
/// possibly in another conversation of the scope. `None` when any secret or
/// its record no longer exists; such an action is not reviewed by AI.
pub(crate) async fn source_records_on<C: ConnectionTrait>(
    db: &C,
    session: &desk_diagnose_core::session::PersistedAgentSession,
    refs: &[&str],
) -> Result<Option<Vec<desk_diagnose_core::approval_review::SecretSourceRecord>>, sea_orm::DbErr> {
    use crate::entity::agent_session;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let (scope, _) = session.agent_role.secret_scope(&session.conversation_id);
    let sources = secret_store::sources(db, &session.actor_id, scope, refs)
        .await
        .map_err(|error| match error {
            SecretStoreError::Backend(error) => error,
            _ => sea_orm::DbErr::Custom("owner secret sources are unavailable".into()),
        })?;
    let mut records = Vec::with_capacity(refs.len());
    for reference in refs {
        let Some(source) = sources
            .iter()
            .find(|source| source.secret_ref == *reference)
        else {
            return Ok(None);
        };
        let message = if source.conversation_id == session.conversation_id {
            session
                .conversation
                .iter()
                .find(|message| message.message_id == source.message_id)
                .cloned()
        } else {
            let row = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(&source.conversation_id))
                .filter(agent_session::Column::ActorId.eq(&session.actor_id))
                .one(db)
                .await?;
            row.and_then(|row| {
                desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json)
                    .ok()
            })
            .and_then(|stored| {
                stored
                    .conversation
                    .into_iter()
                    .find(|message| message.message_id == source.message_id)
            })
        };
        let Some(message) = message else {
            return Ok(None);
        };
        records.push(desk_diagnose_core::approval_review::SecretSourceRecord {
            secret_ref: source.secret_ref.clone(),
            kind: source.kind.clone(),
            conversation_id: source.conversation_id.clone(),
            message,
        });
    }
    Ok(Some(records))
}

/// The secrets an exact command may release: those of the conversation scope
/// of the authorized owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SecretRelease {
    pub owner: String,
    pub scope: String,
}

fn release_error(code: DeskErrorCode, message: &str) -> AgentError {
    AgentError {
        kind: AgentErrorKind::PermissionDenied,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: Some(code.code()),
    }
}

/// The current values of the secrets `refs` names, for the one frame about to
/// be sent. A deleted or missing secret, or one the current key cannot open,
/// releases nothing.
pub(crate) async fn release_values(
    db: &impl ConfigConnection,
    release: &SecretRelease,
    refs: &[&str],
) -> Result<SecretValues, AgentError> {
    let key = key(db).await.ok_or_else(|| {
        release_error(
            DeskErrorCode::AI_SECRETS_DISABLED,
            "secret_unavailable: secrets are not available on this host. Nothing was executed.",
        )
    })?;
    secret_store::release(db, &key, &release.owner, &release.scope, refs)
        .await
        .map(SecretValues)
        .map_err(|error| match error {
            SecretStoreError::Unavailable => release_error(
                DeskErrorCode::AI_SECRET_UNAVAILABLE,
                "secret_unavailable: a referenced secret can no longer be decrypted; ask the owner to insert it again. Nothing was executed.",
            ),
            SecretStoreError::NotFound => release_error(
                DeskErrorCode::AI_SECRET_NOT_FOUND,
                "secret_unknown: a referenced secret does not exist in this conversation or was deleted. Nothing was executed.",
            ),
            SecretStoreError::Extract(_)
            | SecretStoreError::TooLong
            | SecretStoreError::Backend(_) => AgentError {
                kind: AgentErrorKind::Internal,
                message: "owner secrets could not be loaded".into(),
                retryable: true,
                safe_for_model: true,
                error_code: None,
            },
        })
}

#[cfg(test)]
mod tests;
