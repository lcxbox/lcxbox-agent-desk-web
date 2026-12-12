use super::*;
use desk_agent_data_store::secret_store::SecretBinding;
use desk_diagnose_core::chat::{ChatMessage, ChatRole};
use desk_diagnose_core::session::PersistedAgentSession;
use sea_orm::{ActiveModelTrait, Set};

async fn db() -> crate::config::connection::DatabaseConnection {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    db
}

fn session(id: &str) -> PersistedAgentSession {
    PersistedAgentSession::new(
        id,
        "1",
        "device",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-12-01T00:00:00Z",
    )
}

async fn store(
    db: &crate::config::connection::DatabaseConnection,
    session: &PersistedAgentSession,
) {
    let now = desk_agent_data_store::datetime::utc_now();
    crate::entity::agent_session::ActiveModel {
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(0),
        lease_token: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
}

/// One secret entered by `message_id` of `source`, bound to `scope`.
async fn entered(
    db: &crate::config::connection::DatabaseConnection,
    origin: &str,
    scope: &str,
    source: &str,
    message_id: &str,
) -> String {
    let key = key(db).await.unwrap();
    let refs = secret_store::prepare_owner_input(
        db,
        &key,
        "1",
        &SecretOrigin::Ask {
            owner_request_id: origin,
        },
        &["<secret:in1>"],
        &[format!("{origin}-secret-value")],
        &desk_diagnose_core::redaction::CustomRules::none(),
        |_| true,
        0,
    )
    .await
    .unwrap()
    .entered_refs;
    secret_store::bind_entered(
        db,
        "1",
        &refs,
        &SecretBinding {
            scope_id: scope,
            container_id: scope,
            source_conversation_id: source,
            source_message_id: message_id,
        },
        1,
    )
    .await
    .unwrap();
    refs[0].clone()
}

#[tokio::test]
async fn without_a_key_inserted_secrets_are_refused_and_text_is_unchanged() {
    let db = db().await;
    db.config_context()
        .update::<_, sea_orm::DbErr, _>(|config| {
            config.secret_store = Default::default();
            Ok(Some(()))
        })
        .await
        .unwrap();
    let mut ask = AiAgentAsk {
        question: "use <secret:in1>".into(),
        client_message_id: "message".into(),
        secret_inputs: vec!["value".into()],
        ..Default::default()
    };
    let refused = prepare_ask(&db, "1", "conversation", &mut ask, 1024)
        .await
        .unwrap_err();
    assert_eq!(refused.code, DeskErrorCode::AI_SECRETS_DISABLED);
    let api_key = format!("sk-proj-{}", "Q7".repeat(14));
    let mut plain = AiAgentAsk {
        question: format!("use {api_key}"),
        client_message_id: "message".into(),
        ..Default::default()
    };
    assert!(
        prepare_ask(&db, "1", "conversation", &mut plain, 1024)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(plain.question, format!("use {api_key}"));
    assert!(
        known_for(&db, "1", "conversation")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_subagent_turn_uses_its_root_secrets() {
    let db = db().await;
    let reference = entered(&db, "root-input", "root", "root", "root-message").await;
    let child = session("child");
    crate::entity::agent_subagent::ActiveModel {
        subagent_id: Set("subagent".into()),
        actor_id: Set("1".into()),
        device_id: Set("device".into()),
        root_conversation_id: Set("root".into()),
        child_conversation_id: Set(child.conversation_id.clone()),
        origin_key: Set("origin".into()),
        name: Set("child".into()),
        instructions: Set("help".into()),
        creation_label_json: Set("{}".into()),
        device_refs_json: Set(None),
        activation: Set(0),
        activation_model_calls: Set(0),
        activation_tool_calls: Set(0),
        model_calls_used: Set(0),
        tool_calls_used: Set(0),
        ended_seq: Set(0),
        owner_read_seq: Set(0),
        deleted_at_ms: Set(None),
        version: Set(0),
        created_at: Set(0),
        updated_at: Set(0),
        ..Default::default()
    }
    .insert(&*db)
    .await
    .unwrap();
    assert_eq!(scope_of(&*db, "child").await.unwrap(), "root");
    assert!(
        known_for_conversation(&db, "1", "child")
            .await
            .unwrap()
            .contains(&reference)
    );
    // The root conversation always sees its own secret.
    assert!(
        known_for_conversation(&db, "1", "root")
            .await
            .unwrap()
            .contains(&reference)
    );
}

#[tokio::test]
async fn review_sources_come_from_the_entering_record_and_vanish_with_it() {
    let db = db().await;
    let mut root = session("root");
    let mut owner = ChatMessage::text("root-message", ChatRole::User, "use <secret:x> for staging");
    owner.message_id = "root-message".into();
    root.conversation.push(owner.clone());
    store(&db, &root).await;
    let mut child = session("child");
    child.agent_role = desk_diagnose_core::subagent::AgentRole::subagent_for_test("root");
    let mut answer = ChatMessage::text("question-result-wait", ChatRole::Tool, "answer text");
    answer.message_id = "question-result-wait".into();
    child.conversation.push(answer.clone());
    let from_root = entered(&db, "root-input", "root", "root", "root-message").await;
    let from_answer = entered(&db, "answer-input", "root", "child", "question-result-wait").await;
    let refs = [from_root.as_str(), from_answer.as_str()];
    let records = source_records_on(&*db, &child, &refs)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].conversation_id, "root");
    assert_eq!(records[0].message.text, owner.text);
    assert_eq!(records[1].conversation_id, "child");
    assert_eq!(records[1].message.text, answer.text);
    assert_eq!(records[1].kind, "password");
    // The owner message is gone: the action is not reviewed by AI.
    let mut edited = root.clone();
    edited.conversation.clear();
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    crate::entity::agent_session::Entity::update_many()
        .col_expr(
            crate::entity::agent_session::Column::StateJson,
            sea_orm::sea_query::Expr::value(edited.encode_json_for_storage().unwrap()),
        )
        .filter(crate::entity::agent_session::Column::ConversationId.eq("root"))
        .exec(&*db)
        .await
        .unwrap();
    assert!(
        source_records_on(&*db, &child, &refs)
            .await
            .unwrap()
            .is_none()
    );
    // A deleted secret has no source either.
    secret_store::delete_secret(&*db, "1", "root", &from_answer)
        .await
        .unwrap();
    assert!(
        source_records_on(&*db, &child, &[from_answer.as_str()])
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn prepare_ask_extracts_secrets_across_question_and_explicit_skill_arguments() {
    use desk_agent_protocol::ai_agent::{
        ExplicitSkillInvocation, MAX_EXPLICIT_SKILL_ARGUMENTS_BYTES,
    };

    let db = db().await;
    let mut ask = AiAgentAsk {
        question: "run diagnostics <secret:in1>".into(),
        client_message_id: "message-skills-1".into(),
        explicit_skills: vec![
            ExplicitSkillInvocation {
                skill_ref: "bundled/browser-control".into(),
                arguments: Some("token <secret:in2> target".into()),
            },
            ExplicitSkillInvocation {
                skill_ref: "bundled/web-research".into(),
                arguments: None,
            },
        ],
        secret_inputs: vec!["q-secret-value".into(), "arg-secret-value".into()],
        ..Default::default()
    };
    let refs = prepare_ask(&db, "1", "conv-skill-secrets", &mut ask, 1000)
        .await
        .unwrap();
    assert_eq!(refs.len(), 2);
    assert!(ask.question.contains(&format!("<secret:{}>", refs[0])));
    assert!(!ask.question.contains("q-secret-value"));
    assert_eq!(
        ask.explicit_skills[0].arguments.as_deref(),
        Some(format!("token <secret:{}> target", refs[1]).as_str())
    );
    assert!(ask.explicit_skills[1].arguments.is_none());
    assert!(ask.secret_inputs.is_empty());

    let mut overflow = AiAgentAsk {
        question: "ok".into(),
        client_message_id: "message-skills-2".into(),
        explicit_skills: vec![ExplicitSkillInvocation {
            skill_ref: "bundled/browser-control".into(),
            arguments: Some(format!(
                "{}<secret:in1>",
                "a".repeat(MAX_EXPLICIT_SKILL_ARGUMENTS_BYTES - 10)
            )),
        }],
        secret_inputs: vec!["very-long-secret-value".into()],
        ..Default::default()
    };
    let error = prepare_ask(&db, "1", "conv-skill-secrets", &mut overflow, 1000)
        .await
        .unwrap_err();
    assert_eq!(error.code, DeskErrorCode::INVALID_PARAMS);
}
