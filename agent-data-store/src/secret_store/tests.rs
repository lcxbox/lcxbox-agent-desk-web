use super::*;
use sea_orm::{Database, DatabaseConnection, Schema};

const OWNER: &str = "owner-1";
const DAY: i64 = UNBOUND_RETENTION_MS;

async fn db() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    crate::entity::register_schema(sea_orm::SchemaBuilder::new(Schema::new(
        db.get_database_backend(),
    )))
    .sync(&db)
    .await
    .unwrap();
    db
}

fn key() -> SecretKey {
    SecretKey::new([7; 32])
}

fn ask(id: &str) -> SecretOrigin<'_> {
    SecretOrigin::Ask {
        owner_request_id: id,
    }
}

fn binding(scope: &str) -> SecretBinding<'_> {
    SecretBinding {
        scope_id: scope,
        container_id: scope,
        source_conversation_id: scope,
        source_message_id: "message",
    }
}

async fn prepare(
    db: &DatabaseConnection,
    origin: &SecretOrigin<'_>,
    texts: &[&str],
    inputs: &[&str],
    now: i64,
) -> Result<PreparedInput, SecretStoreError> {
    let inputs: Vec<String> = inputs.iter().map(|value| (*value).to_owned()).collect();
    prepare_owner_input(
        db,
        &key(),
        OWNER,
        origin,
        texts,
        &inputs,
        &CustomRules::none(),
        |_| true,
        now,
    )
    .await
}

async fn rows(db: &DatabaseConnection) -> Vec<secret::Model> {
    use sea_orm::QueryOrder;
    secret::Entity::find()
        .order_by_asc(secret::Column::Id)
        .all(db)
        .await
        .unwrap()
}

#[test]
fn sealed_values_open_only_with_the_same_key_owner_and_reference() {
    let key = key();
    let sealed = key.seal(OWNER, "abcdefghijklmnop", "hunter2");
    assert_eq!(sealed.nonce.len(), 12);
    assert_ne!(sealed.ciphertext, b"hunter2");
    let open = |key: &SecretKey, owner: &str, reference: &str, sealed: &Sealed| {
        key.open(owner, reference, &sealed.nonce, &sealed.ciphertext)
    };
    assert_eq!(
        open(&key, OWNER, "abcdefghijklmnop", &sealed).unwrap(),
        "hunter2"
    );
    assert!(open(&key, "owner-2", "abcdefghijklmnop", &sealed).is_err());
    assert!(open(&key, OWNER, "qrstuvwxyz234567", &sealed).is_err());
    assert!(open(&SecretKey::new([8; 32]), OWNER, "abcdefghijklmnop", &sealed).is_err());
    let mut tampered = sealed.clone();
    tampered.ciphertext[0] ^= 1;
    assert!(open(&key, OWNER, "abcdefghijklmnop", &tampered).is_err());
    // A fresh nonce each time.
    assert_ne!(
        key.seal(OWNER, "abcdefghijklmnop", "hunter2").nonce,
        sealed.nonce
    );
    assert!(!format!("{key:?}").contains('7'));
    assert!(SecretKey::from_slice(&[1; 31]).is_none());
    assert!(SecretKey::from_slice(&[1; 32]).is_some());
}

#[test]
fn references_are_deterministic_per_input_identity_and_slot() {
    let key = key();
    let first = key.derive_ref(&ask("request-1"), 0);
    assert!(desk_diagnose_core::redaction::is_secret_ref(&first));
    assert_eq!(first, key.derive_ref(&ask("request-1"), 0));
    assert_ne!(first, key.derive_ref(&ask("request-1"), 1));
    assert_ne!(first, key.derive_ref(&ask("request-2"), 0));
    assert_ne!(
        first,
        SecretKey::new([8; 32]).derive_ref(&ask("request-1"), 0)
    );
    let answer = |actor, wait, client| SecretOrigin::Answer {
        actor,
        wait_id: wait,
        client_request_id: client,
    };
    let reference = key.derive_ref(&answer("1", "wait", "client"), 0);
    assert_ne!(reference, key.derive_ref(&answer("1", "waitc", "lient"), 0));
    assert_ne!(reference, key.derive_ref(&ask("request-1"), 0));
    // The same owner reusing one message id in two conversations gets two
    // queue identities and so two references.
    let in_a = crate::main_request::owner_request_id(OWNER, "conversation-a", "message-1");
    let in_b = crate::main_request::owner_request_id(OWNER, "conversation-b", "message-1");
    assert_ne!(
        key.derive_ref(&ask(&in_a), 0),
        key.derive_ref(&ask(&in_b), 0)
    );
}

#[tokio::test]
async fn a_resent_input_converts_identically_and_never_revives_a_deleted_secret() {
    let db = db().await;
    let origin = ask("request-1");
    let first = prepare(
        &db,
        &origin,
        &["login <secret:in1> password=abc12345"],
        &["pa ss"],
        1,
    )
    .await
    .unwrap();
    assert_eq!(first.entered_refs.len(), 2);
    assert_eq!(
        first.texts,
        [format!(
            "login <secret:{}> password=<secret:{}>",
            first.entered_refs[0], first.entered_refs[1]
        )]
    );
    let stored = rows(&db).await;
    assert_eq!(stored.len(), 2);
    assert!(
        stored
            .iter()
            .all(|row| row.scope_id.is_none() && !row.deleted)
    );
    assert_eq!(stored[0].kind, "password");
    assert!(
        !stored[0]
            .ciphertext
            .as_ref()
            .unwrap()
            .windows(5)
            .any(|w| w == b"pa ss")
    );

    // A concurrent duplicate and a later resend share the rows.
    let (again, concurrent) = tokio::join!(
        prepare(
            &db,
            &origin,
            &["login <secret:in1> password=abc12345"],
            &["pa ss"],
            2
        ),
        prepare(
            &db,
            &origin,
            &["login <secret:in1> password=abc12345"],
            &["pa ss"],
            2
        ),
    );
    assert_eq!(again.unwrap(), first);
    assert_eq!(concurrent.unwrap(), first);
    assert_eq!(rows(&db).await, stored);

    // Deleted, then resent: the tombstone stays.
    bind_entered(&db, OWNER, &first.entered_refs, &binding("conv"), 3)
        .await
        .unwrap();
    assert!(
        delete_secret(&db, OWNER, "conv", &first.entered_refs[0])
            .await
            .unwrap()
    );
    assert!(
        !delete_secret(&db, OWNER, "conv", &first.entered_refs[0])
            .await
            .unwrap()
    );
    let resent = prepare(
        &db,
        &origin,
        &["login <secret:in1> password=abc12345"],
        &["pa ss"],
        4,
    )
    .await
    .unwrap();
    assert_eq!(resent, first);
    let tombstone = &rows(&db).await[0];
    assert!(tombstone.deleted && tombstone.nonce.is_none() && tombstone.ciphertext.is_none());
    let known = load_known(&db, &key(), OWNER, "conv").await.unwrap();
    assert!(!known.contains(&first.entered_refs[0]));
    assert!(known.contains(&first.entered_refs[1]));

    // Another input gets other references.
    let other = prepare(&db, &ask("request-2"), &["<secret:in1>"], &["pa ss"], 5)
        .await
        .unwrap();
    assert!(!first.entered_refs.contains(&other.entered_refs[0]));
}

#[tokio::test]
async fn rejected_or_oversized_inputs_store_nothing() {
    let db = db().await;
    assert!(matches!(
        prepare(&db, &ask("r"), &["<secret:in2>"], &["x"], 1).await,
        Err(SecretStoreError::Extract(ExtractError::UnknownInput))
    ));
    // The placeholder is longer than the marker: the converted text is
    // checked against the caller's limit before any row is written.
    let original = "<secret:in1>";
    let result = prepare_owner_input(
        &db,
        &key(),
        OWNER,
        &ask("r"),
        &[original],
        &["value".to_owned()],
        &CustomRules::none(),
        |texts| texts.iter().all(|text| text.len() <= original.len()),
        1,
    )
    .await;
    assert!(matches!(result, Err(SecretStoreError::TooLong)));
    assert!(rows(&db).await.is_empty());
    // Plain text needs no row.
    let plain = prepare(&db, &ask("r"), &["hello"], &[], 1).await.unwrap();
    assert_eq!(plain.texts, ["hello"]);
    assert!(plain.entered_refs.is_empty());
    assert!(rows(&db).await.is_empty());
}

#[tokio::test]
async fn binding_takes_only_the_entered_rows_and_never_rebinds() {
    let db = db().await;
    let native = prepare(&db, &ask("native"), &["<secret:in1>"], &["one-value"], 1)
        .await
        .unwrap();
    let queued = prepare(&db, &ask("queued"), &["<secret:in1>"], &["two-value"], 1)
        .await
        .unwrap();
    // A native input binds by its entered references.
    assert_eq!(
        bind_entered(&db, OWNER, &native.entered_refs, &binding("main"), 2)
            .await
            .unwrap(),
        1
    );
    // A reference copied into another work is not entered there.
    assert_eq!(
        bind_entered(&db, "owner-2", &native.entered_refs, &binding("other"), 2)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        bind_entered(&db, OWNER, &native.entered_refs, &binding("other"), 3)
            .await
            .unwrap(),
        0
    );
    // A queued input binds through its request on activation.
    assert_eq!(
        link_request(&db, OWNER, &queued.entered_refs, "request-q")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        bind_request(&db, OWNER, "request-q", &binding("work"), 4)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        bind_request(&db, OWNER, "request-q", &binding("elsewhere"), 5)
            .await
            .unwrap(),
        0
    );
    let main = load_known(&db, &key(), OWNER, "main").await.unwrap();
    assert!(main.contains(&native.entered_refs[0]));
    assert!(!main.contains(&queued.entered_refs[0]));
    assert!(
        load_known(&db, &key(), OWNER, "other")
            .await
            .unwrap()
            .is_empty()
    );
    let work = load_known(&db, &key(), OWNER, "work").await.unwrap();
    assert!(work.contains(&queued.entered_refs[0]));
    assert_eq!(
        work.replace("x two-value"),
        format!("x <secret:{}>", queued.entered_refs[0])
    );
    let listed = list_for_scope(&db, OWNER, "work").await.unwrap();
    assert_eq!(
        listed,
        [SecretListing {
            secret_ref: queued.entered_refs[0].clone(),
            kind: "password".into(),
            created_at: 1,
        }]
    );
    assert!(
        list_for_scope(&db, "owner-2", "work")
            .await
            .unwrap()
            .is_empty()
    );
    // A value the current key cannot open is not usable.
    assert!(
        load_known(&db, &SecretKey::new([9; 32]), OWNER, "work")
            .await
            .unwrap()
            .is_empty()
    );
}

async fn queue(db: &DatabaseConnection, request_id: &str, state: &str) {
    request::Entity::insert(request::ActiveModel {
        request_id: Set(request_id.into()),
        conversation_id: Set("conv".into()),
        actor_id: Set(OWNER.into()),
        client_message_id: Set(request_id.into()),
        submission_sha256: Set("0".repeat(64)),
        state: Set(state.into()),
        failure: Set(None),
        pending_input_json: Set(None),
        reply_connection_id: Set(None),
        coordinated: Set(false),
        first_dispatch_json: Set(None),
        first_worker_request_id: Set(None),
        coordination_attempts: Set(0),
        retry_at_ms: Set(None),
        activation_attempts: Set(0),
        activation_retry_at_ms: Set(None),
        activation_claim: Set(0),
        failure_error_code: Set(None),
        input_revision: Set(None),
        accepted_at_ms: Set(0),
        updated_at_ms: Set(0),
        ..Default::default()
    })
    .exec_without_returning(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn unbound_rows_expire_unless_a_queued_request_still_needs_them() {
    let db = db().await;
    let mut refs = Vec::new();
    for name in ["orphan-1", "bound-01", "queued-1", "cancel-1", "fresh-01"] {
        let now = if name == "fresh-01" { DAY } else { 0 };
        refs.push(
            prepare(&db, &ask(name), &["<secret:in1>"], &[name], now)
                .await
                .unwrap()
                .entered_refs,
        );
    }
    bind_entered(&db, OWNER, &refs[1], &binding("conv"), 1)
        .await
        .unwrap();
    link_request(&db, OWNER, &refs[2], "request-queued")
        .await
        .unwrap();
    link_request(&db, OWNER, &refs[3], "request-cancelled")
        .await
        .unwrap();
    queue(&db, "request-queued", crate::main_request::QUEUED).await;
    queue(&db, "request-cancelled", "cancelled").await;
    // 25 hours later.
    assert_eq!(purge_unbound_expired(&db, DAY + DAY / 24).await.unwrap(), 2);
    let left: Vec<_> = rows(&db)
        .await
        .into_iter()
        .map(|row| row.secret_ref)
        .collect();
    assert_eq!(
        left,
        [refs[1][0].clone(), refs[2][0].clone(), refs[4][0].clone()]
    );
    // The queued request activates late and still binds its secret.
    assert_eq!(
        bind_request(&db, OWNER, "request-queued", &binding("work"), DAY * 2)
            .await
            .unwrap(),
        1
    );
    assert!(
        load_known(&db, &key(), OWNER, "work")
            .await
            .unwrap()
            .contains(&refs[2][0])
    );
}

#[tokio::test]
async fn deletion_follows_the_conversation_its_requests_and_the_owner() {
    let db = db().await;
    let mut refs = Vec::new();
    for name in ["work-one", "work-two", "main-one", "pending1", "another1"] {
        refs.push(
            prepare(&db, &ask(name), &["<secret:in1>"], &[name], 0)
                .await
                .unwrap()
                .entered_refs,
        );
    }
    let work = |scope| SecretBinding {
        scope_id: scope,
        container_id: "workbench",
        source_conversation_id: scope,
        source_message_id: "m",
    };
    bind_entered(&db, OWNER, &refs[0], &work("work-1"), 1)
        .await
        .unwrap();
    bind_entered(&db, OWNER, &refs[1], &work("work-2"), 1)
        .await
        .unwrap();
    bind_entered(&db, OWNER, &refs[2], &binding("main"), 1)
        .await
        .unwrap();
    link_request(&db, OWNER, &refs[3], "request-pending")
        .await
        .unwrap();
    // Deleting the workbench removes every work's secrets.
    assert_eq!(
        delete_for_scope_or_container(&db, ["workbench"])
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        delete_for_requests(&db, &["request-pending".into()])
            .await
            .unwrap(),
        1
    );
    assert_eq!(rows(&db).await.len(), 2);
    assert_eq!(
        delete_for_scope_or_container(&db, ["main"]).await.unwrap(),
        1
    );
    assert_eq!(delete_for_owner(&db, OWNER).await.unwrap(), 1);
    assert!(rows(&db).await.is_empty());
}

#[test]
fn a_configured_key_round_trips_through_base64_and_rejects_other_lengths() {
    let key = SecretKey::generate();
    let encoded = key.to_base64();
    let decoded = SecretKey::from_base64(&format!(" {encoded}\n")).unwrap();
    let sealed = key.seal(OWNER, "abcdefghijklmnop", "value");
    assert_eq!(
        decoded
            .open(OWNER, "abcdefghijklmnop", &sealed.nonce, &sealed.ciphertext)
            .unwrap(),
        "value"
    );
    assert_ne!(SecretKey::generate().to_base64(), encoded);
    assert!(SecretKey::from_base64("c2hvcnQ=").is_none());
    assert!(SecretKey::from_base64("not base64").is_none());
    assert!(!format!("{key:?}").contains(&encoded));
}

#[tokio::test]
async fn a_dispatch_releases_exactly_the_live_referenced_secrets_of_its_scope() {
    let db = db().await;
    let entered = prepare(
        &db,
        &ask("message-1"),
        &["<secret:in1> and <secret:in2>"],
        &["first-value", "second-value"],
        0,
    )
    .await
    .unwrap()
    .entered_refs;
    let other = prepare(
        &db,
        &ask("message-2"),
        &["<secret:in1>"],
        &["third-value"],
        0,
    )
    .await
    .unwrap()
    .entered_refs;
    bind_entered(&db, OWNER, &entered, &binding("conv"), 1)
        .await
        .unwrap();
    bind_entered(&db, OWNER, &other, &binding("other"), 1)
        .await
        .unwrap();
    let released = release(&db, &key(), OWNER, "conv", &[entered[1].as_str()])
        .await
        .unwrap();
    assert_eq!(
        released.into_iter().collect::<Vec<_>>(),
        [(entered[1].clone(), "second-value".to_owned())]
    );
    // Another scope's secret, a deleted one and an unknown reference release
    // nothing.
    assert!(matches!(
        release(&db, &key(), OWNER, "conv", &[other[0].as_str()]).await,
        Err(SecretStoreError::NotFound)
    ));
    assert!(
        delete_secret(&db, OWNER, "conv", &entered[0])
            .await
            .unwrap()
    );
    assert!(matches!(
        release(
            &db,
            &key(),
            OWNER,
            "conv",
            &[entered[0].as_str(), entered[1].as_str()]
        )
        .await,
        Err(SecretStoreError::NotFound)
    ));
    // A changed key cannot open the stored value.
    assert!(matches!(
        release(
            &db,
            &SecretKey::new([9; 32]),
            OWNER,
            "conv",
            &[entered[1].as_str()]
        )
        .await,
        Err(SecretStoreError::Unavailable)
    ));
    // The source of the live secret names where the owner entered it.
    let found = sources(
        &db,
        OWNER,
        "conv",
        &[entered[0].as_str(), entered[1].as_str()],
    )
    .await
    .unwrap();
    assert_eq!(
        found,
        [SecretSource {
            secret_ref: entered[1].clone(),
            kind: "password".into(),
            conversation_id: "conv".into(),
            message_id: "message".into(),
        }]
    );
}

#[tokio::test]
async fn a_queued_request_material_sees_its_own_and_its_scope_values_only() {
    let db = db().await;
    let own = prepare(
        &db,
        &ask("queued-a"),
        &["<secret:in1>"],
        &["same-long-value"],
        0,
    )
    .await
    .unwrap()
    .entered_refs;
    let theirs = prepare(
        &db,
        &ask("queued-b"),
        &["<secret:in1>"],
        &["same-long-value"],
        0,
    )
    .await
    .unwrap()
    .entered_refs;
    let bound = prepare(
        &db,
        &ask("admitted"),
        &["<secret:in1>"],
        &["bound-long-value"],
        0,
    )
    .await
    .unwrap()
    .entered_refs;
    link_request(&db, OWNER, &own, "request-a").await.unwrap();
    link_request(&db, OWNER, &theirs, "request-b")
        .await
        .unwrap();
    bind_entered(&db, OWNER, &bound, &binding("conv"), 1)
        .await
        .unwrap();
    let known = load_for_request(&db, &key(), OWNER, "request-a", "conv")
        .await
        .unwrap();
    assert!(known.contains(&own[0]) && known.contains(&bound[0]));
    assert!(!known.contains(&theirs[0]));
    // Equal values of two requests keep their own references.
    let other = load_for_request(&db, &key(), OWNER, "request-b", "conv")
        .await
        .unwrap();
    assert_eq!(
        known.replace("issue body: same-long-value"),
        format!("issue body: <secret:{}>", own[0])
    );
    assert_eq!(
        other.replace("issue body: same-long-value"),
        format!("issue body: <secret:{}>", theirs[0])
    );
}

#[tokio::test]
async fn deleting_a_conversation_queue_removes_the_secrets_its_requests_carry() {
    let db = db().await;
    let pending = prepare(
        &db,
        &ask("pending-1"),
        &["<secret:in1>"],
        &["pending-value"],
        0,
    )
    .await
    .unwrap()
    .entered_refs;
    let admitted = prepare(
        &db,
        &ask("admitted-1"),
        &["<secret:in1>"],
        &["admitted-val"],
        0,
    )
    .await
    .unwrap()
    .entered_refs;
    link_request(&db, OWNER, &pending, "request-pending")
        .await
        .unwrap();
    bind_entered(&db, OWNER, &admitted, &binding("other"), 1)
        .await
        .unwrap();
    queue(&db, "request-pending", crate::main_request::QUEUED).await;
    crate::main_request::delete_for_conversation(&db, OWNER, "conv")
        .await
        .unwrap();
    let left: Vec<_> = rows(&db)
        .await
        .into_iter()
        .map(|row| row.secret_ref)
        .collect();
    assert_eq!(left, admitted);
}
