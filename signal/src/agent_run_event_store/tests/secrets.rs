//! Owner secrets from the decoded input to the admitting conversation: only
//! placeholders are stored, and only the admitted input's secrets are bound.

use super::*;
use desk_agent_data_store::secret_store;
use desk_agent_protocol::ai_agent::AiAgentAsk;

const PASSWORD: &str = "pa ss\"wo$(rd)!";

fn api_key() -> String {
    format!("sk-proj-{}", "Q7".repeat(14))
}

/// Every stored byte of the database files; secret values must not appear.
fn stored_bytes(path: &std::path::Path) -> Vec<u8> {
    let mut bytes = std::fs::read(path).unwrap();
    for suffix in ["-wal", "-journal"] {
        let mut extra = path.as_os_str().to_owned();
        extra.push(suffix);
        if let Ok(more) = std::fs::read(std::path::PathBuf::from(extra)) {
            bytes.extend(more);
        }
    }
    bytes
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

fn assert_no_plaintext(path: &std::path::Path) {
    let bytes = stored_bytes(path);
    for value in [api_key(), PASSWORD.to_owned(), "wo$(rd)".to_owned()] {
        assert!(!contains(&bytes, &value), "stored plaintext {value}");
    }
}

fn ask(
    message_id: &str,
    conversation: Option<&str>,
    question: &str,
    inputs: &[&str],
) -> AiAgentAsk {
    AiAgentAsk {
        question: question.into(),
        client_message_id: message_id.into(),
        client_timezone: "UTC".into(),
        conversation_id: conversation.map(str::to_owned),
        secret_inputs: inputs.iter().map(|value| (*value).to_owned()).collect(),
        ..Default::default()
    }
}

/// The converted ask as the control entry hands it on.
async fn convert(
    db: &DatabaseConnection,
    device: &str,
    frame: &str,
    mut ask: AiAgentAsk,
) -> (AiAgentAsk, Vec<String>, String) {
    let actor = owner_actor();
    let conversation =
        crate::ai_agent_orchestrator::owner_submission_conversation(&actor, device, &ask, frame)
            .unwrap();
    let refs = crate::agent_secrets::prepare_ask(db, &actor, &conversation, &mut ask, 16 * 1024)
        .await
        .unwrap();
    (ask, refs, conversation)
}

async fn bound(db: &DatabaseConnection, scope: &str) -> Vec<String> {
    let key = crate::agent_secrets::key(db).await.unwrap();
    let known = secret_store::load_known(db, &key, &owner_actor(), scope)
        .await
        .unwrap();
    known.refs().map(str::to_owned).collect()
}

#[tokio::test]
async fn a_native_input_stores_placeholders_binds_its_secrets_and_replays_identically() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("native-secrets.sqlite");
    let db = file_db(&path).await;
    let store = SignalAgentRunEventStore::new(db.clone());
    let question = format!("Call the API with {} as <secret:in1>", api_key());
    let original = ask("message-1", None, &question, &[PASSWORD]);
    let (converted, refs, conversation) =
        convert(&db, "device-1", "frame-1", original.clone()).await;
    assert_eq!(refs.len(), 2);
    assert!(converted.secret_inputs.is_empty());
    assert!(!converted.question.contains(&api_key()));
    for reference in &refs {
        assert!(
            converted
                .question
                .contains(&format!("<secret:{reference}>"))
        );
    }
    let mut input = params("event-1", "message-1", &converted.question);
    input.run_id = conversation.clone();
    input.entered_secret_refs = refs.clone();
    let ack = store.append_user_followup(&input).await.unwrap();
    assert!(ack.newly_appended);
    let mut expected = refs.clone();
    expected.sort();
    assert_eq!(bound(&db, &conversation).await, expected);
    // The same message resent converts to the same text and replays.
    let (again, again_refs, _) = convert(&db, "device-1", "frame-1", original).await;
    assert_eq!(again.question, converted.question);
    assert_eq!(again_refs, refs);
    let replay = store.append_user_followup(&input).await.unwrap();
    assert!(!replay.newly_appended);
    assert_eq!(replay.event_seq, ack.event_seq);
    // Another version of the same message, refused by the replay check,
    // never binds the extra secret it entered.
    let (changed, changed_refs, _) = convert(
        &db,
        "device-1",
        "frame-1",
        ask(
            "message-1",
            None,
            &format!("{question} and <secret:in2>"),
            &[PASSWORD, "another-value-9"],
        ),
    )
    .await;
    assert_eq!(changed_refs.len(), 3);
    let mut changed_input = params("event-1", "message-1", &changed.question);
    changed_input.run_id = conversation.clone();
    changed_input.entered_secret_refs = changed_refs.clone();
    assert!(store.append_user_followup(&changed_input).await.is_err());
    assert_eq!(bound(&db, &conversation).await, expected);
    assert_no_plaintext(&path);
}

#[tokio::test]
async fn queued_inputs_carry_their_secrets_until_activation_binds_them() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("queued-secrets.sqlite");
    let db = file_db(&path).await;
    let events = SignalAgentRunEventStore::new(db.clone());
    let (converted, refs, conversation) = convert(
        &db,
        "",
        "frame-q",
        ask(
            "queued-input",
            Some("client-run-1"),
            &format!("Deploy with <secret:in1> and {}", api_key()),
            &[PASSWORD],
        ),
    )
    .await;
    let mut next = params("queued-input", "queued-input", &converted.question);
    next.device_id.clear();
    next.policy_revision = desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
    next.run_id = conversation.clone();
    next.read_context = Some(ReadContextSelection::capture(&[], &next.current_scope).unwrap());
    next.entered_secret_refs = refs.clone();
    let enqueue = || OwnerAdmission::Enqueue {
        ask: &converted,
        limit: 4,
        reply_connection_id: None,
    };
    let OwnerAdmissionResult::Queued { row, .. } = events
        .admit_user_input(&next, None, enqueue())
        .await
        .unwrap()
    else {
        panic!("expected queued input")
    };
    // Queued: linked to the request, not yet usable by any conversation.
    assert!(bound(&db, &conversation).await.is_empty());
    let linked = desk_agent_data_store::entity::agent_secret::Entity::find()
        .all(&db)
        .await
        .unwrap();
    assert_eq!(linked.len(), 2);
    assert!(
        linked
            .iter()
            .all(|row_| row_.request_id.as_deref() == Some(row.request_id.as_str()))
    );
    // A queued replay neither relinks nor binds.
    assert!(matches!(
        events
            .admit_user_input(&next, None, enqueue())
            .await
            .unwrap(),
        OwnerAdmissionResult::Queued { .. }
    ));
    // Activation binds them to the conversation that admits the input, with
    // the message as their source.
    let mut activated = next.clone();
    activated.entered_secret_refs.clear();
    events
        .admit_user_input(
            &activated,
            None,
            OwnerAdmission::Activate {
                issue_source: None,
                request_id: &row.request_id,
            },
        )
        .await
        .unwrap()
        .native()
        .unwrap();
    let mut expected = refs.clone();
    expected.sort();
    assert_eq!(bound(&db, &conversation).await, expected);
    let rows = desk_agent_data_store::entity::agent_secret::Entity::find()
        .all(&db)
        .await
        .unwrap();
    assert!(rows.iter().all(|row| {
        row.source_conversation_id.as_deref() == Some(conversation.as_str())
            && row.source_message_id.as_deref() == Some("queued-input")
            && row.container_id.as_deref() == Some(conversation.as_str())
    }));
    assert_no_plaintext(&path);
}

#[tokio::test]
async fn workbench_works_see_only_their_own_secrets_and_deletion_removes_queued_ones() {
    use desk_diagnose_core::native_ids::workbench_work_conversation;
    use sea_orm::{ActiveModelTrait, Set};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workbench-secrets.sqlite");
    let db = file_db(&path).await;
    let store = SignalAgentRunEventStore::new(db.clone());
    let now = desk_agent_data_store::datetime::utc_now();
    let actor = owner_actor();
    let workbench_id = desk_diagnose_core::conversation_key::derive_agent_conversation_key(
        &actor,
        desk_diagnose_core::conversation_key::AgentConversationScope::Personal,
        "client-run-1",
    );
    let mut root = PersistedAgentSession::new_workbench_coordinator(
        &actor,
        &workbench_id,
        None,
        desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        scope(),
        &now.to_rfc3339(),
    )
    .unwrap();
    root.adopt_client_metadata(Some("client-run-1"), AgentSessionSurface::AiAgent);
    agent_session::ActiveModel {
        conversation_id: Set(root.conversation_id.clone()),
        actor_id: Set(actor.clone()),
        device_id: Set(String::new()),
        state_json: Set(root.encode_json_for_storage().unwrap()),
        conversation_schema_version: Set(Some(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
        ))),
        version: Set(root.version),
        lease_token: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let mut works = Vec::new();
    for (message, value) in [
        ("work-a", "first-work-value"),
        ("work-b", "second-work-value"),
    ] {
        let (converted, refs, conversation) = convert(
            &db,
            "",
            message,
            ask(message, Some("client-run-1"), "Use <secret:in1>", &[value]),
        )
        .await;
        assert_eq!(conversation, workbench_id);
        let mut input = params(message, message, &converted.question);
        input.device_id.clear();
        input.run_id = workbench_id.clone();
        input.policy_revision = desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
        input.created_at = now.to_rfc3339();
        input.read_context =
            Some(ReadContextSelection::capture(&[], &input.current_scope).unwrap());
        input.entered_secret_refs = refs.clone();
        let OwnerAdmissionResult::Queued { row, .. } = store
            .admit_user_input(
                &input,
                None,
                OwnerAdmission::Enqueue {
                    ask: &converted,
                    limit: 4,
                    reply_connection_id: None,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected queued work");
        };
        input.run_id = workbench_work_conversation(&actor, &workbench_id, &row.request_id);
        input.entered_secret_refs.clear();
        works.push((input, row.request_id, refs));
    }
    let (a, request_a, refs_a) = &works[0];
    store
        .admit_user_input(
            a,
            None,
            OwnerAdmission::Activate {
                issue_source: None,
                request_id: request_a,
            },
        )
        .await
        .unwrap()
        .native()
        .unwrap();
    // The first work uses its own secret only; the second is still queued.
    assert_eq!(bound(&db, &a.run_id).await, refs_a.clone());
    let rows = desk_agent_data_store::entity::agent_secret::Entity::find()
        .all(&db)
        .await
        .unwrap();
    let first = rows.iter().find(|row| row.secret_ref == refs_a[0]).unwrap();
    assert_eq!(first.container_id.as_deref(), Some(workbench_id.as_str()));
    assert!(
        rows.iter()
            .find(|row| row.secret_ref == works[1].2[0])
            .unwrap()
            .scope_id
            .is_none()
    );
    // Deleting the workbench removes the active work's secret and the one
    // its unactivated request carries.
    crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .delete_for_subject(&workbench_id, &actor, "")
        .await
        .unwrap();
    assert!(
        desk_agent_data_store::entity::agent_secret::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .is_empty()
    );
    assert_no_plaintext(&path);
}
