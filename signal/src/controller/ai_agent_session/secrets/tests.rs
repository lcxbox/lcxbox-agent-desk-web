use super::*;
use desk_agent_data_store::secret_store::{self, SecretBinding, SecretOrigin};
use sea_orm::{ActiveModelTrait, Set};

async fn body(response: HttpResponse) -> serde_json::Value {
    serde_json::from_slice(
        &actix_web::body::to_bytes(response.into_body())
            .await
            .unwrap(),
    )
    .unwrap()
}

async fn conversation(db: &crate::config::connection::DatabaseConnection, id: &str, actor: &str) {
    let now = desk_agent_data_store::datetime::utc_now();
    agent_session::ActiveModel {
        conversation_id: Set(id.into()),
        actor_id: Set(actor.into()),
        device_id: Set("device".into()),
        state_json: Set("{}".into()),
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

#[actix_web::test]
async fn the_owner_lists_kinds_never_values_and_deletes_one_secret() {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    conversation(&db, "mine", "1").await;
    conversation(&db, "theirs", "2").await;
    let key = crate::agent_secrets::key(&db).await.unwrap();
    let refs = secret_store::prepare_owner_input(
        &db,
        &key,
        "1",
        &SecretOrigin::Ask {
            owner_request_id: "listed",
        },
        &["<secret:in1>"],
        &["listed-secret-value".to_owned()],
        &desk_diagnose_core::redaction::CustomRules::none(),
        |_| true,
        5,
    )
    .await
    .unwrap()
    .entered_refs;
    secret_store::bind_entered(
        &db,
        "1",
        &refs,
        &SecretBinding {
            scope_id: "mine",
            container_id: "mine",
            source_conversation_id: "mine",
            source_message_id: "message",
        },
        6,
    )
    .await
    .unwrap();
    let listed = body(list(&db, "1", "mine").await).await;
    assert_eq!(
        listed["data"],
        serde_json::json!([{"secretRef": refs[0], "kind": "password", "createdAt": 5}])
    );
    assert!(!listed.to_string().contains("listed-secret-value"));
    // Another owner's conversation is refused for listing and deletion.
    for response in [
        list(&db, "1", "theirs").await,
        delete(
            &db,
            "1",
            &DeleteAgentSecret {
                session_id: "theirs".into(),
                secret_ref: refs[0].clone(),
            },
        )
        .await,
    ] {
        assert_eq!(
            body(response).await["code"],
            DeskErrorCode::PERMISSION_ERROR.code()
        );
    }
    let request = DeleteAgentSecret {
        session_id: "mine".into(),
        secret_ref: refs[0].clone(),
    };
    let delete_one = || delete(&db, "1", &request);
    assert_eq!(body(delete_one().await).await["data"], true);
    assert_eq!(
        body(delete_one().await).await["code"],
        DeskErrorCode::AI_SECRET_NOT_FOUND.code()
    );
    assert_eq!(
        body(list(&db, "1", "mine").await).await["data"],
        serde_json::json!([])
    );
}
