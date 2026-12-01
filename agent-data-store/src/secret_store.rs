//! Owner secrets: encryption at rest, deterministic references and the
//! lifecycle of `agent_secret` rows. Hosts call these functions inside their
//! own transactions; they hold the key, the custom rules and the clock.
//!
//! An owner input is converted once, right after it is decoded and its size
//! is checked. Each secret gets a reference derived from the input identity,
//! so a resent input converts to the same text and its rows already exist.
//! Rows are written unbound and bound to the conversation that admits the
//! input; unbound rows that no queued request still needs expire.

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use desk_diagnose_core::redaction::{CustomRules, ExtractError, KnownSecrets};
use hmac::{Hmac, Mac};
use sea_orm::sea_query::{OnConflict, Query};
use sea_orm::{ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, QueryFilter, Set};
use sha2::Sha256;

use crate::entity::agent_main_request as request;
use crate::entity::agent_secret as secret;

/// Unbound rows older than this are removed unless a queued request still
/// carries them.
pub const UNBOUND_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
const NONCE_BYTES: usize = 12;

/// The 32-byte master key. `Debug` never prints it.
#[derive(Clone)]
pub struct SecretKey([u8; 32]);

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey(..)")
    }
}

/// Where an owner input came from. Its encoding is the input identity a
/// reference is derived from; questions and answers never share one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretOrigin<'a> {
    /// A message, by its queue identity (`main_request::owner_request_id`).
    Ask { owner_request_id: &'a str },
    /// An answer to an owner question.
    Answer {
        actor: &'a str,
        wait_id: &'a str,
        client_request_id: &'a str,
    },
}

impl SecretOrigin<'_> {
    fn encode(&self) -> Vec<u8> {
        let fields: &[&str] = match self {
            Self::Ask { owner_request_id } => &["ask", owner_request_id],
            Self::Answer {
                actor,
                wait_id,
                client_request_id,
            } => &["answer", actor, wait_id, client_request_id],
        };
        let mut out = Vec::new();
        for field in fields {
            push_field(&mut out, field.as_bytes());
        }
        out
    }
}

fn push_field(out: &mut Vec<u8>, field: &[u8]) {
    out.extend_from_slice(&(field.len() as u64).to_be_bytes());
    out.extend_from_slice(field);
}

#[derive(Debug)]
pub enum SecretStoreError {
    /// The input cannot be converted; nothing was stored.
    Extract(ExtractError),
    /// The converted input breaks the caller's size limit; nothing was stored.
    TooLong,
    /// A stored value cannot be decrypted with the current key.
    Unavailable,
    /// A referenced secret is not bound to the scope or was deleted.
    NotFound,
    Backend(DbErr),
}

impl From<DbErr> for SecretStoreError {
    fn from(error: DbErr) -> Self {
        Self::Backend(error)
    }
}

impl From<SecretStoreError> for DbErr {
    fn from(error: SecretStoreError) -> Self {
        match error {
            SecretStoreError::Backend(error) => error,
            _ => DbErr::Custom("owner secret store operation failed".into()),
        }
    }
}

/// An encrypted value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
}

impl SecretKey {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// `None` unless `bytes` is exactly 32 bytes long.
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }

    /// A fresh random key.
    pub fn generate() -> Self {
        use aes_gcm::aead::rand_core::RngCore;
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    /// The key from its configured form: standard base64 of 32 bytes.
    pub fn from_base64(encoded: &str) -> Option<Self> {
        use base64::Engine;
        Self::from_slice(
            &base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .ok()?,
        )
    }

    /// The configured form read by [`Self::from_base64`].
    pub fn to_base64(&self) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(self.0)
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new(&self.0.into())
    }

    fn mac(key: &[u8]) -> Hmac<Sha256> {
        <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts any key length")
    }

    /// The reference of slot `slot` of the input from `origin`: lowercase
    /// base32 of an HMAC under a subkey derived from the master key.
    pub fn derive_ref(&self, origin: &SecretOrigin<'_>, slot: usize) -> String {
        let mut subkey = Self::mac(&self.0);
        subkey.update(b"desk agent secret reference v1");
        let subkey = subkey.finalize().into_bytes();
        let mut mac = Self::mac(&subkey);
        mac.update(&origin.encode());
        mac.update(&(slot as u64).to_be_bytes());
        base32(&mac.finalize().into_bytes()[..10])
    }

    /// AES-256-GCM under a fresh random nonce, bound to the owner and the
    /// reference.
    pub fn seal(&self, owner: &str, secret_ref: &str, value: &str) -> Sealed {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = self
            .cipher()
            .encrypt(
                &nonce,
                Payload {
                    msg: value.as_bytes(),
                    aad: &aad(owner, secret_ref),
                },
            )
            .expect("AES-GCM encrypts any bounded value");
        Sealed {
            nonce: nonce.to_vec(),
            ciphertext,
        }
    }

    pub fn open(
        &self,
        owner: &str,
        secret_ref: &str,
        nonce: &[u8],
        ciphertext: &[u8],
    ) -> Result<String, SecretStoreError> {
        if nonce.len() != NONCE_BYTES {
            return Err(SecretStoreError::Unavailable);
        }
        let plain = self
            .cipher()
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: &aad(owner, secret_ref),
                },
            )
            .map_err(|_| SecretStoreError::Unavailable)?;
        String::from_utf8(plain).map_err(|_| SecretStoreError::Unavailable)
    }
}

fn aad(owner: &str, secret_ref: &str) -> Vec<u8> {
    let mut out = Vec::new();
    push_field(&mut out, owner.as_bytes());
    push_field(&mut out, secret_ref.as_bytes());
    out
}

fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::new();
    let mut buffer = 0u32;
    let mut bits = 0;
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[((buffer >> bits) & 31) as usize]));
        }
    }
    out
}

/// A converted owner input: the texts with placeholders and the references
/// this input entered, which alone may be bound for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedInput {
    pub texts: Vec<String>,
    pub entered_refs: Vec<String>,
}

/// Convert an owner input and store its secrets unbound. `fits` checks the
/// converted texts against the caller's size limit before anything is
/// written. A row that already exists (a resend, a concurrent duplicate or a
/// deleted secret) is left as it is.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_owner_input(
    db: &impl ConnectionTrait,
    key: &SecretKey,
    owner: &str,
    origin: &SecretOrigin<'_>,
    texts: &[&str],
    inputs: &[String],
    custom: &CustomRules,
    fits: impl FnOnce(&[String]) -> bool,
    now_ms: i64,
) -> Result<PreparedInput, SecretStoreError> {
    let converted = desk_diagnose_core::redaction::extract_user_secrets(texts, inputs, custom)
        .map_err(SecretStoreError::Extract)?;
    let refs: Vec<String> = (0..converted.slots.len())
        .map(|slot| key.derive_ref(origin, slot))
        .collect();
    let texts = converted
        .render(&refs)
        .expect("one reference per converted slot");
    if !fits(&texts) {
        return Err(SecretStoreError::TooLong);
    }
    for (slot, secret_ref) in converted.slots.iter().zip(&refs) {
        let sealed = key.seal(owner, secret_ref, &slot.value);
        secret::Entity::insert(secret::ActiveModel {
            secret_ref: Set(secret_ref.clone()),
            owner_user_id: Set(owner.into()),
            kind: Set(slot.kind.clone()),
            request_id: Set(None),
            scope_id: Set(None),
            container_id: Set(None),
            source_conversation_id: Set(None),
            source_message_id: Set(None),
            nonce: Set(Some(sealed.nonce)),
            ciphertext: Set(Some(sealed.ciphertext)),
            deleted: Set(false),
            created_at: Set(now_ms),
            bound_at: Set(None),
            ..Default::default()
        })
        .on_conflict(
            OnConflict::column(secret::Column::SecretRef)
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    }
    Ok(PreparedInput {
        texts,
        entered_refs: refs,
    })
}

/// The conversation an admitted input binds its secrets to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretBinding<'a> {
    /// The conversation whose turns may use the secrets.
    pub scope_id: &'a str,
    /// The root conversation or workbench whose deletion removes them.
    pub container_id: &'a str,
    /// Where the owner entered them: a message, or an answer record that may
    /// live in a subagent conversation.
    pub source_conversation_id: &'a str,
    pub source_message_id: &'a str,
}

fn bind_values(binding: &SecretBinding<'_>, now_ms: i64) -> secret::ActiveModel {
    secret::ActiveModel {
        scope_id: Set(Some(binding.scope_id.into())),
        container_id: Set(Some(binding.container_id.into())),
        source_conversation_id: Set(Some(binding.source_conversation_id.into())),
        source_message_id: Set(Some(binding.source_message_id.into())),
        bound_at: Set(Some(now_ms)),
        ..Default::default()
    }
}

/// Bind the still unbound rows an input entered. A row already bound to any
/// conversation keeps its binding.
pub async fn bind_entered(
    db: &impl ConnectionTrait,
    owner: &str,
    entered_refs: &[String],
    binding: &SecretBinding<'_>,
    now_ms: i64,
) -> Result<u64, SecretStoreError> {
    if entered_refs.is_empty() {
        return Ok(0);
    }
    Ok(secret::Entity::update_many()
        .set(bind_values(binding, now_ms))
        .filter(secret::Column::OwnerUserId.eq(owner))
        .filter(secret::Column::SecretRef.is_in(entered_refs.iter().cloned()))
        .filter(secret::Column::ScopeId.is_null())
        .exec(db)
        .await?
        .rows_affected)
}

/// Record the queued request that carries an input's unbound rows.
pub async fn link_request(
    db: &impl ConnectionTrait,
    owner: &str,
    entered_refs: &[String],
    request_id: &str,
) -> Result<u64, SecretStoreError> {
    if entered_refs.is_empty() {
        return Ok(0);
    }
    Ok(secret::Entity::update_many()
        .set(secret::ActiveModel {
            request_id: Set(Some(request_id.into())),
            ..Default::default()
        })
        .filter(secret::Column::OwnerUserId.eq(owner))
        .filter(secret::Column::SecretRef.is_in(entered_refs.iter().cloned()))
        .filter(secret::Column::ScopeId.is_null())
        .filter(secret::Column::RequestId.is_null())
        .exec(db)
        .await?
        .rows_affected)
}

/// Bind the unbound rows of a queued request when it is admitted.
pub async fn bind_request(
    db: &impl ConnectionTrait,
    owner: &str,
    request_id: &str,
    binding: &SecretBinding<'_>,
    now_ms: i64,
) -> Result<u64, SecretStoreError> {
    Ok(secret::Entity::update_many()
        .set(bind_values(binding, now_ms))
        .filter(secret::Column::OwnerUserId.eq(owner))
        .filter(secret::Column::RequestId.eq(request_id))
        .filter(secret::Column::ScopeId.is_null())
        .exec(db)
        .await?
        .rows_affected)
}

/// Delete one secret of a conversation: its value is cleared and the row kept,
/// so the same input resent never stores it again. Returns whether a live
/// secret was deleted.
pub async fn delete_secret(
    db: &impl ConnectionTrait,
    owner: &str,
    scope_id: &str,
    secret_ref: &str,
) -> Result<bool, SecretStoreError> {
    let result = secret::Entity::update_many()
        .set(secret::ActiveModel {
            nonce: Set(None),
            ciphertext: Set(None),
            deleted: Set(true),
            ..Default::default()
        })
        .filter(secret::Column::OwnerUserId.eq(owner))
        .filter(secret::Column::ScopeId.eq(scope_id))
        .filter(secret::Column::SecretRef.eq(secret_ref))
        .filter(secret::Column::Deleted.eq(false))
        .exec(db)
        .await?;
    Ok(result.rows_affected == 1)
}

/// Remove the rows of deleted or expired conversations: those they may use
/// and those they are responsible for, such as every work of a workbench.
pub async fn delete_for_scope_or_container<'a>(
    db: &impl ConnectionTrait,
    ids: impl IntoIterator<Item = &'a str> + Clone,
) -> Result<u64, SecretStoreError> {
    Ok(secret::Entity::delete_many()
        .filter(
            Condition::any()
                .add(secret::Column::ScopeId.is_in(ids.clone()))
                .add(secret::Column::ContainerId.is_in(ids)),
        )
        .exec(db)
        .await?
        .rows_affected)
}

/// Remove the unbound rows of queued requests that are removed unactivated.
pub async fn delete_for_requests(
    db: &impl ConnectionTrait,
    request_ids: &[String],
) -> Result<u64, SecretStoreError> {
    if request_ids.is_empty() {
        return Ok(0);
    }
    Ok(secret::Entity::delete_many()
        .filter(secret::Column::RequestId.is_in(request_ids.iter().cloned()))
        .filter(secret::Column::ScopeId.is_null())
        .exec(db)
        .await?
        .rows_affected)
}

/// Remove every row of an owner whose account is deleted.
pub async fn delete_for_owner(
    db: &impl ConnectionTrait,
    owner: &str,
) -> Result<u64, SecretStoreError> {
    Ok(secret::Entity::delete_many()
        .filter(secret::Column::OwnerUserId.eq(owner))
        .exec(db)
        .await?
        .rows_affected)
}

/// Remove rows that stayed unbound for [`UNBOUND_RETENTION_MS`], except those
/// of a request that is still queued (including one backing off), which binds
/// them when it is activated.
pub async fn purge_unbound_expired(
    db: &impl ConnectionTrait,
    now_ms: i64,
) -> Result<u64, SecretStoreError> {
    let queued = Query::select()
        .column(request::Column::RequestId)
        .from(request::Entity)
        .and_where(request::Column::State.eq(crate::main_request::QUEUED))
        .to_owned();
    Ok(secret::Entity::delete_many()
        .filter(secret::Column::ScopeId.is_null())
        .filter(secret::Column::CreatedAt.lt(now_ms.saturating_sub(UNBOUND_RETENTION_MS)))
        .filter(
            Condition::any()
                .add(secret::Column::RequestId.is_null())
                .add(secret::Column::RequestId.not_in_subquery(queued)),
        )
        .exec(db)
        .await?
        .rows_affected)
}

/// The usable secrets bound to `scope_id`, decrypted for one model call or
/// dispatch. A value the current key cannot open is left out, so its
/// reference is not usable.
pub async fn load_known(
    db: &impl ConnectionTrait,
    key: &SecretKey,
    owner: &str,
    scope_id: &str,
) -> Result<KnownSecrets, SecretStoreError> {
    known_where(
        db,
        key,
        owner,
        Condition::all().add(secret::Column::ScopeId.eq(scope_id)),
    )
    .await
}

/// The values the materials of one queued request may hold: the secrets its
/// input entered and those bound to the conversation it activates in.
pub async fn load_for_request(
    db: &impl ConnectionTrait,
    key: &SecretKey,
    owner: &str,
    request_id: &str,
    scope_id: &str,
) -> Result<KnownSecrets, SecretStoreError> {
    known_where(
        db,
        key,
        owner,
        Condition::any()
            .add(secret::Column::ScopeId.eq(scope_id))
            .add(
                Condition::all()
                    .add(secret::Column::RequestId.eq(request_id))
                    .add(secret::Column::ScopeId.is_null()),
            ),
    )
    .await
}

async fn known_where(
    db: &impl ConnectionTrait,
    key: &SecretKey,
    owner: &str,
    rows: Condition,
) -> Result<KnownSecrets, SecretStoreError> {
    let rows = secret::Entity::find()
        .filter(secret::Column::OwnerUserId.eq(owner))
        .filter(rows)
        .filter(secret::Column::Deleted.eq(false))
        .all(db)
        .await?;
    Ok(KnownSecrets::new(rows.into_iter().filter_map(|row| {
        let value = key
            .open(
                owner,
                &row.secret_ref,
                row.nonce.as_deref()?,
                row.ciphertext.as_deref()?,
            )
            .ok()?;
        Some((row.secret_ref, value))
    })))
}

/// Decrypt exactly the secrets `refs` names for one dispatch: each must be
/// bound to `scope_id` and not deleted.
pub async fn release(
    db: &impl ConnectionTrait,
    key: &SecretKey,
    owner: &str,
    scope_id: &str,
    refs: &[&str],
) -> Result<std::collections::BTreeMap<String, String>, SecretStoreError> {
    let rows = secret::Entity::find()
        .filter(secret::Column::OwnerUserId.eq(owner))
        .filter(secret::Column::ScopeId.eq(scope_id))
        .filter(secret::Column::Deleted.eq(false))
        .filter(secret::Column::SecretRef.is_in(refs.iter().copied()))
        .all(db)
        .await?;
    let mut values = std::collections::BTreeMap::new();
    for reference in refs {
        let row = rows
            .iter()
            .find(|row| row.secret_ref == *reference)
            .ok_or(SecretStoreError::NotFound)?;
        let (Some(nonce), Some(ciphertext)) = (&row.nonce, &row.ciphertext) else {
            return Err(SecretStoreError::Unavailable);
        };
        values.insert(
            row.secret_ref.clone(),
            key.open(owner, reference, nonce, ciphertext)?,
        );
    }
    Ok(values)
}

/// Where the owner entered one live secret bound to a scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretSource {
    pub secret_ref: String,
    pub kind: String,
    pub conversation_id: String,
    pub message_id: String,
}

/// The sources of the live secrets among `refs` bound to `scope_id`. A
/// reference without a live bound secret is missing from the result.
pub async fn sources(
    db: &impl ConnectionTrait,
    owner: &str,
    scope_id: &str,
    refs: &[&str],
) -> Result<Vec<SecretSource>, SecretStoreError> {
    Ok(secret::Entity::find()
        .filter(secret::Column::OwnerUserId.eq(owner))
        .filter(secret::Column::ScopeId.eq(scope_id))
        .filter(secret::Column::Deleted.eq(false))
        .filter(secret::Column::SecretRef.is_in(refs.iter().copied()))
        .all(db)
        .await?
        .into_iter()
        .filter_map(|row| {
            Some(SecretSource {
                conversation_id: row.source_conversation_id?,
                message_id: row.source_message_id?,
                secret_ref: row.secret_ref,
                kind: row.kind,
            })
        })
        .collect())
}

/// One bound secret as the owner's list shows it; never its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretListing {
    pub secret_ref: String,
    pub kind: String,
    pub created_at: i64,
}

/// The live secrets bound to `scope_id`, oldest first.
pub async fn list_for_scope(
    db: &impl ConnectionTrait,
    owner: &str,
    scope_id: &str,
) -> Result<Vec<SecretListing>, SecretStoreError> {
    use sea_orm::QueryOrder;
    Ok(secret::Entity::find()
        .filter(secret::Column::OwnerUserId.eq(owner))
        .filter(secret::Column::ScopeId.eq(scope_id))
        .filter(secret::Column::Deleted.eq(false))
        .order_by_asc(secret::Column::CreatedAt)
        .order_by_asc(secret::Column::Id)
        .all(db)
        .await?
        .into_iter()
        .map(|row| SecretListing {
            secret_ref: row.secret_ref,
            kind: row.kind,
            created_at: row.created_at,
        })
        .collect())
}

#[cfg(test)]
mod tests;
