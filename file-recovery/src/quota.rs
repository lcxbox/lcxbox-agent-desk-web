//! Daemon-owned device quota. Workers never open this directory directly.
//!
//! Usage is keyed by scope namespace and settled with absolute values that
//! each OS user's vault reports with its `(vault_instance_id, revision)`.
//! Operations hold idempotent in-flight reservations until a settlement or
//! reconciliation clears them; elapsed time never proves that a backup was
//! removed.
//!
//! Ordering: workers send reservation, settlement and reconciliation requests
//! while holding their vault lock and wait for the reply before releasing it.
//! A reconciliation therefore never interleaves with another worker's
//! reservation of the same vault.
use super::{hash, identity, invalid, namespace_user, storage, valid_id};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, path::Path};

const FORMAT_VERSION: u32 = 1;
const MAX_ENTRIES: usize = 10_000;
const MAX_INDEX_BYTES: u64 = 8 * 1024 * 1024;

/// Reservation identity. The daemon derives it from the authenticated OS user
/// and the worker-supplied scope fields; `operation` equals the record id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaKey {
    pub namespace: String,
    pub os_user: String,
    pub operation: String,
    pub epoch: u64,
}
impl QuotaKey {
    pub fn new(
        scope: &super::Scope,
        conversation: &str,
        operation: &str,
        epoch: u64,
    ) -> io::Result<Self> {
        scope.validate()?;
        identity(conversation)?;
        identity(operation)?;
        Ok(Self {
            namespace: scope.namespace(),
            os_user: hash(scope.os_user.as_bytes()),
            operation: super::record_id(scope, conversation, operation)?,
            epoch,
        })
    }
    /// The key of a vault record, for settling its reservation.
    pub fn for_record(record: &super::Record) -> io::Result<Self> {
        Self::new(
            &record.scope,
            &record.conversation,
            &record.operation,
            record.storage_epoch,
        )
    }
    fn validate(&self) -> io::Result<()> {
        if namespace_user(&self.namespace) == Some(self.os_user.as_str())
            && valid_id(&self.operation)
        {
            Ok(())
        } else {
            Err(invalid("invalid device quota identity"))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultRevision {
    pub vault_instance_id: String,
    pub revision: u64,
}
impl VaultRevision {
    /// Usage of another vault instance always replaces; otherwise only newer.
    fn supersedes(&self, current: Option<&VaultRevision>) -> bool {
        current.is_none_or(|current| {
            current.vault_instance_id != self.vault_instance_id || self.revision > current.revision
        })
    }
}

/// Absolute usage of one OS user's vault: shared ledger bytes plus each
/// namespace's block-rounded object bytes and record bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageReport {
    pub vault_instance_id: String,
    pub revision: u64,
    pub ledger_bytes: u64,
    pub namespaces: BTreeMap<String, u64>,
}
impl UsageReport {
    pub fn total(&self) -> u64 {
        self.namespaces
            .values()
            .fold(self.ledger_bytes, |total, bytes| {
                total.saturating_add(*bytes)
            })
    }
    pub fn vault(&self) -> VaultRevision {
        VaultRevision {
            vault_instance_id: self.vault_instance_id.clone(),
            revision: self.revision,
        }
    }
    fn validate(&self, user: &str) -> io::Result<()> {
        if !valid_id(&self.vault_instance_id)
            || self.namespaces.len() > MAX_ENTRIES
            || self
                .namespaces
                .keys()
                .any(|namespace| namespace_user(namespace) != Some(user))
        {
            return Err(invalid("invalid device quota usage report"));
        }
        Ok(())
    }
}

/// Replaces the OS user's absolute usage and clears every reservation not
/// listed in `live_operations` (record ids). Sent after restart recovery and
/// a sweep, and as part of epoch cleanup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileRequest {
    pub execution_epoch: u64,
    pub usage: UsageReport,
    pub live_operations: Vec<String>,
}

/// Completes an epoch cleanup once a reconciliation at or after the pruned
/// ledger revision has been applied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishEpochRequest {
    pub epoch: u64,
    pub vault: VaultRevision,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochStatus {
    pub epoch: u64,
    pub cleanup_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reservation {
    namespace: String,
    epoch: u64,
    bytes: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettledUsage {
    vault: VaultRevision,
    ledger_bytes: u64,
    namespaces: BTreeMap<String, u64>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UserQuota {
    epoch: u64,
    cleanup_pending: bool,
    usage: Option<SettledUsage>,
    /// The newest reconciliation applied for this user.
    reconciled: Option<VaultRevision>,
    reservations: BTreeMap<String, Reservation>,
}
impl UserQuota {
    fn used(&self) -> u64 {
        let settled = self.usage.as_ref().map_or(0, |usage| {
            usage
                .namespaces
                .values()
                .fold(usage.ledger_bytes, |total, bytes| {
                    total.saturating_add(*bytes)
                })
        });
        self.reservations
            .values()
            .fold(settled, |total, reservation| {
                total.saturating_add(reservation.bytes)
            })
    }
    fn status(&self) -> EpochStatus {
        EpochStatus {
            epoch: self.epoch,
            cleanup_pending: self.cleanup_pending,
        }
    }
    fn apply_usage(&mut self, usage: &UsageReport) -> bool {
        let vault = usage.vault();
        if !vault.supersedes(self.usage.as_ref().map(|usage| &usage.vault)) {
            return false;
        }
        self.usage = Some(SettledUsage {
            vault,
            ledger_bytes: usage.ledger_bytes,
            namespaces: usage.namespaces.clone(),
        });
        true
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    #[serde(default)]
    writers: BTreeMap<String, DeviceWriter>,
    format_version: u32,
    max_bytes: u64,
    retention_days: u32,
    users: BTreeMap<String, UserQuota>,
}
impl Default for Ledger {
    fn default() -> Self {
        Self {
            writers: BTreeMap::new(),
            format_version: FORMAT_VERSION,
            max_bytes: super::Policy::default().max_bytes,
            retention_days: super::Policy::default().retention_days,
            users: BTreeMap::new(),
        }
    }
}

pub struct DeviceQuota {
    storage: storage::Root,
}
pub struct LockedDeviceQuota {
    storage: storage::Locked,
    ledger: Ledger,
    failed: bool,
}
/// Ledger directory of a daemon that runs as the signed-in user.
pub const USER_LEDGER: &str = "file-recovery-quota";
/// Ledger directory of the system service. A separate name keeps the two
/// owners apart: switching between portable and service mode never asks one
/// identity to open a private directory the other one owns.
pub const SERVICE_LEDGER: &str = "file-recovery-quota-service";

impl DeviceQuota {
    /// Root belongs to the daemon's trusted runtime, never a worker-supplied path.
    pub fn open(daemon_data_root: &Path) -> io::Result<Self> {
        Self::open_named(daemon_data_root, USER_LEDGER)
    }
    /// Open the ledger kept in `ledger` (one of [`USER_LEDGER`] and
    /// [`SERVICE_LEDGER`]) under the daemon's data root.
    pub fn open_named(daemon_data_root: &Path, ledger: &str) -> io::Result<Self> {
        if ![USER_LEDGER, SERVICE_LEDGER].contains(&ledger) {
            return Err(invalid("unknown device quota ledger"));
        }
        Ok(Self {
            storage: storage::Root::open_named(daemon_data_root, ledger)?,
        })
    }
    pub fn lock(&self) -> io::Result<LockedDeviceQuota> {
        let storage = self.storage.lock()?;
        let (ledger, reset) = match storage.read("index.json", MAX_INDEX_BYTES) {
            Ok(bytes) => {
                let value: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|error| super::undecodable("device quota index", &error))?;
                if value
                    .get("format_version")
                    .and_then(serde_json::Value::as_u64)
                    == Some(u64::from(FORMAT_VERSION))
                {
                    let ledger = serde_json::from_value(value)
                        .map_err(|error| super::undecodable("device quota index", &error))?;
                    (ledger, false)
                } else {
                    // Unreleased format: rebuilt, not migrated. Epochs realign
                    // through the workers' next reconciliation.
                    (Ledger::default(), true)
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                storage.validate_missing_index()?;
                (Ledger::default(), false)
            }
            Err(error) => return Err(error),
        };
        super::Policy {
            retention_days: ledger.retention_days,
            max_bytes: ledger.max_bytes,
        }
        .validate()?;
        if ledger.users.len() > MAX_ENTRIES {
            return Err(invalid("device quota index exceeds its bound"));
        }
        let mut reservations = 0usize;
        for (user, quota) in &ledger.users {
            reservations += quota.reservations.len();
            if !valid_id(user)
                || quota.reservations.iter().any(|(operation, reservation)| {
                    !valid_id(operation)
                        || namespace_user(&reservation.namespace) != Some(user.as_str())
                        || reservation.epoch > quota.epoch
                })
            {
                return Err(invalid("device quota index identity is corrupt"));
            }
        }
        if reservations > MAX_ENTRIES {
            return Err(invalid("device quota index exceeds its bound"));
        }
        let mut locked = LockedDeviceQuota {
            storage,
            ledger,
            failed: false,
        };
        if reset {
            let ledger = locked.ledger.clone();
            locked.persist(ledger)?;
        }
        Ok(locked)
    }
}
#[cfg(test)]
fn validate_limit(max_bytes: u64) -> io::Result<()> {
    super::Policy {
        retention_days: 7,
        max_bytes,
    }
    .validate()
}
impl LockedDeviceQuota {
    fn user(&self, os_user: &str) -> io::Result<(String, UserQuota)> {
        identity(os_user)?;
        let user = hash(os_user.as_bytes());
        let quota = self.ledger.users.get(&user).cloned().unwrap_or_default();
        Ok((user, quota))
    }
    pub fn epoch(&self, os_user: &str) -> io::Result<EpochStatus> {
        Ok(self.user(os_user)?.1.status())
    }
    fn store_user(&mut self, user: String, quota: UserQuota) -> io::Result<()> {
        if !self.ledger.users.contains_key(&user) && self.ledger.users.len() >= MAX_ENTRIES {
            return Err(invalid("device quota user index exhausted"));
        }
        let mut next = self.ledger.clone();
        next.users.insert(user, quota);
        self.persist(next)
    }
    /// Close the old execution epoch before the worker prunes replay indexes.
    pub fn begin_epoch_cleanup(&mut self, os_user: &str, expected: u64) -> io::Result<EpochStatus> {
        self.require_healthy()?;
        let (user, mut quota) = self.user(os_user)?;
        let epoch = expected
            .checked_add(1)
            .ok_or_else(|| invalid("quota epoch exhausted"))?;
        if quota.epoch == epoch {
            return Ok(quota.status());
        }
        if quota.epoch != expected {
            return Err(invalid("quota epoch changed"));
        }
        if quota.cleanup_pending {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "quota epoch cleanup is pending",
            ));
        }
        quota.epoch = epoch;
        quota.cleanup_pending = true;
        let status = quota.status();
        self.store_user(user, quota)?;
        Ok(status)
    }
    /// Complete the epoch cleanup after a reconciliation of the pruned vault.
    pub fn finish_epoch_cleanup(
        &mut self,
        os_user: &str,
        request: &FinishEpochRequest,
    ) -> io::Result<EpochStatus> {
        self.require_healthy()?;
        let (user, mut quota) = self.user(os_user)?;
        if quota.epoch != request.epoch || request.epoch == 0 {
            return Err(invalid("quota epoch changed"));
        }
        if !quota.cleanup_pending {
            return Ok(quota.status());
        }
        if !quota.reconciled.as_ref().is_some_and(|reconciled| {
            reconciled.vault_instance_id == request.vault.vault_instance_id
                && reconciled.revision >= request.vault.revision
        }) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "quota reconciliation after epoch pruning is pending",
            ));
        }
        quota.cleanup_pending = false;
        quota
            .reservations
            .retain(|_, reservation| reservation.epoch >= request.epoch);
        let status = quota.status();
        self.store_user(user, quota)?;
        Ok(status)
    }
    fn require_healthy(&self) -> io::Result<()> {
        if self.failed {
            Err(io::Error::other(
                "device quota write failed; reopen before further operations",
            ))
        } else {
            Ok(())
        }
    }
    pub fn policy(&self) -> super::Policy {
        super::Policy {
            retention_days: self.ledger.retention_days,
            max_bytes: self.ledger.max_bytes,
        }
    }
    pub fn set_policy(&mut self, policy: super::Policy) -> io::Result<()> {
        policy.validate()?;
        let mut next = self.ledger.clone();
        next.max_bytes = policy.max_bytes;
        next.retention_days = policy.retention_days;
        self.persist(next)
    }
    pub fn max_bytes(&self) -> u64 {
        self.ledger.max_bytes
    }
    /// Settled absolute usage plus in-flight reservations of all users.
    pub fn used_bytes(&self) -> u64 {
        self.ledger
            .users
            .values()
            .fold(0, |used, quota| used.saturating_add(quota.used()))
    }
    /// In-flight reservations; part of `used_bytes`, not additional usage.
    pub fn reserved_bytes(&self) -> u64 {
        self.ledger
            .users
            .values()
            .flat_map(|quota| quota.reservations.values())
            .fold(0, |total, reservation| {
                total.saturating_add(reservation.bytes)
            })
    }
    /// Publish the new in-memory state only after its durable write succeeds.
    fn persist(&mut self, next: Ledger) -> io::Result<()> {
        let bytes = serde_json::to_vec(&next)?;
        if bytes.len() as u64 > MAX_INDEX_BYTES {
            return Err(invalid("device quota index capacity exhausted"));
        }
        self.require_healthy()?;
        if let Err(error) = self.storage.write_index(&bytes) {
            // Rename may have succeeded before a later sync failure. Never
            // continue allocating from a potentially stale in-memory ledger.
            self.failed = true;
            return Err(error);
        }
        self.ledger = next;
        Ok(())
    }
    #[cfg(test)]
    /// Lower limits stop new reservations; existing backup materials are retained.
    pub fn set_limit(&mut self, max_bytes: u64) -> io::Result<()> {
        validate_limit(max_bytes)?;
        let mut next = self.ledger.clone();
        next.max_bytes = max_bytes;
        self.persist(next)
    }
    /// Reserve an upper bound before a worker publishes backup objects. The
    /// bound is cumulative per operation: a retry with the same or a smaller
    /// value changes nothing, a larger value grows the reservation.
    pub fn reserve(&mut self, key: &QuotaKey, bytes: u64) -> io::Result<()> {
        self.require_healthy()?;
        key.validate()?;
        if bytes == 0 {
            return Err(invalid("invalid device quota reservation"));
        }
        let mut quota = self
            .ledger
            .users
            .get(&key.os_user)
            .cloned()
            .unwrap_or_default();
        if key.epoch != quota.epoch || quota.cleanup_pending {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "backup execution epoch is closed or being cleaned",
            ));
        }
        let existing = quota.reservations.get(&key.operation);
        if let Some(existing) = existing {
            if existing.namespace != key.namespace || existing.epoch != key.epoch {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "device quota operation already recorded",
                ));
            }
            if bytes <= existing.bytes {
                return Ok(());
            }
        }
        let growth = bytes - existing.map_or(0, |existing| existing.bytes);
        let reservations: usize = self
            .ledger
            .users
            .values()
            .map(|quota| quota.reservations.len())
            .sum();
        if (existing.is_none() && reservations >= MAX_ENTRIES)
            || self.used_bytes().saturating_add(growth) > self.ledger.max_bytes
        {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "device file backup capacity exhausted; file was not changed",
            ));
        }
        quota.reservations.insert(
            key.operation.clone(),
            Reservation {
                namespace: key.namespace.clone(),
                epoch: key.epoch,
                bytes,
            },
        );
        self.store_user(key.os_user.clone(), quota)
    }
    /// Two-part settlement: clearing the operation's reservation always
    /// applies (idempotently); the absolute usage applies only when it is
    /// newer than the stored report. Returns whether the usage was applied.
    pub fn settle(
        &mut self,
        os_user: &str,
        clear: Option<&QuotaKey>,
        usage: &UsageReport,
    ) -> io::Result<bool> {
        self.require_healthy()?;
        let (user, mut quota) = self.user(os_user)?;
        usage.validate(&user)?;
        if let Some(key) = clear {
            key.validate()?;
            if key.os_user != user {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "quota operation belongs to another OS user",
                ));
            }
            quota.reservations.remove(&key.operation);
        }
        let applied = quota.apply_usage(usage);
        if self.ledger.users.get(&user) != Some(&quota) {
            self.store_user(user, quota)?;
        }
        Ok(applied)
    }
    /// Replace the user's absolute usage, clear reservations of operations
    /// that are no longer live and align the execution epoch, which only moves
    /// forward: a rebuilt quota ledger adopts the vault's epoch and a rebuilt
    /// vault adopts the returned one.
    pub fn reconcile(
        &mut self,
        os_user: &str,
        request: &ReconcileRequest,
    ) -> io::Result<EpochStatus> {
        self.require_healthy()?;
        let (user, mut quota) = self.user(os_user)?;
        request.usage.validate(&user)?;
        if request.live_operations.len() > MAX_ENTRIES
            || request.live_operations.iter().any(|id| !valid_id(id))
        {
            return Err(invalid("invalid device quota reconciliation"));
        }
        quota.apply_usage(&request.usage);
        let vault = request.usage.vault();
        if vault.supersedes(quota.reconciled.as_ref()) || quota.reconciled.as_ref() == Some(&vault)
        {
            quota.reconciled = Some(vault);
        }
        quota
            .reservations
            .retain(|operation, _| request.live_operations.contains(operation));
        if !quota.cleanup_pending && request.execution_epoch > quota.epoch {
            quota.epoch = request.execution_epoch;
        }
        let status = quota.status();
        if self.ledger.users.get(&user) != Some(&quota) {
            self.store_user(user, quota)?;
        }
        Ok(status)
    }
}

#[cfg(test)]
#[path = "quota_tests.rs"]
mod tests;

/// Public metadata snapshot of a registered device writer, used by OS-backed
/// liveness reconciliation to prune entries proven dead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceWriterInfo {
    pub id: String,
    pub user: String,
    pub restoring: bool,
    pub boot_id: Option<String>,
    pub containment: Option<String>,
}

/// The local vault coordinates writers of the same OS user. This device
/// ledger covers other users and root PTYs with no user vault.
#[derive(Clone, Serialize, Deserialize)]
struct DeviceWriter {
    user: String,
    roots: Vec<(String, Option<Vec<String>>)>,
    restoring: bool,
    overlap: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    containment: Option<String>,
}

impl DeviceWriter {
    fn intersects(&self, other: &Self) -> bool {
        self.user != other.user
            && (self.roots.is_empty()
                || other.roots.is_empty()
                || self.roots.iter().any(|(a, parents)| {
                    other.roots.iter().any(|(b, ancestors)| {
                        a == b
                            || parents.as_ref().is_none_or(|ids| ids.contains(b))
                            || ancestors.as_ref().is_none_or(|ids| ids.contains(a))
                    })
                }))
    }

    fn info(&self, id: &str) -> DeviceWriterInfo {
        DeviceWriterInfo {
            id: id.to_owned(),
            user: self.user.clone(),
            restoring: self.restoring,
            boot_id: self.boot_id.clone(),
            containment: self.containment.clone(),
        }
    }
}

impl LockedDeviceQuota {
    fn enter_writer_with_boot(
        &mut self,
        user: &str,
        id: &str,
        roots: Vec<(String, Option<Vec<String>>)>,
        restoring: bool,
        current_boot: Option<String>,
    ) -> io::Result<()> {
        let mut writer = DeviceWriter {
            user: user.to_owned(),
            roots,
            restoring,
            overlap: false,
            boot_id: current_boot.clone(),
            containment: None,
        };
        let mut ledger = self.ledger.clone();
        // A writer stamped with a different OS boot cannot still be running.
        // Entries without a boot id remain conservative until explicitly proven dead.
        if let Some(boot) = current_boot.as_deref() {
            ledger
                .writers
                .retain(|_, existing| existing.boot_id.as_deref().is_none_or(|b| b == boot));
        }
        if ledger.writers.contains_key(id) || ledger.writers.len() >= MAX_ENTRIES {
            return Err(invalid("device writer unavailable"));
        }
        for active in ledger
            .writers
            .values_mut()
            .filter(|w| w.intersects(&writer))
        {
            if restoring || active.restoring {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "restore conflicts with a device writer",
                ));
            }
            active.overlap = true;
        }
        writer.overlap = ledger.writers.values().any(|w| w.intersects(&writer));
        ledger.writers.insert(id.to_owned(), writer);
        self.persist(ledger)
    }

    pub fn enter_writer(
        &mut self,
        user: &str,
        id: &str,
        roots: Vec<(String, Option<Vec<String>>)>,
        restoring: bool,
    ) -> io::Result<()> {
        self.enter_writer_with_boot(
            user,
            id,
            roots,
            restoring,
            crate::clock_guard::current_boot_id(),
        )
    }

    /// Record the OS containment identity (for example a systemd scope name)
    /// once the writer process has spawned, enabling liveness reconciliation.
    pub fn set_writer_containment(
        &mut self,
        user: &str,
        id: &str,
        containment: String,
    ) -> io::Result<()> {
        let mut ledger = self.ledger.clone();
        let writer = ledger
            .writers
            .get_mut(id)
            .filter(|w| w.user == user)
            .ok_or_else(|| invalid("unknown device writer"))?;
        writer.containment = Some(containment);
        self.persist(ledger)
    }

    /// Remove writers that the caller proves are no longer alive (for example
    /// after verifying their OS containment scope is empty or from a prior boot).
    pub fn prune_writers(
        &mut self,
        mut is_dead: impl FnMut(&DeviceWriterInfo) -> bool,
    ) -> io::Result<usize> {
        let mut ledger = self.ledger.clone();
        let before = ledger.writers.len();
        ledger
            .writers
            .retain(|id, writer| !is_dead(&writer.info(id)));
        let removed = before.saturating_sub(ledger.writers.len());
        if removed > 0 {
            self.persist(ledger)?;
        }
        Ok(removed)
    }

    pub fn finish_writer(&mut self, user: &str, id: &str) -> io::Result<bool> {
        let mut ledger = self.ledger.clone();
        let writer = ledger
            .writers
            .remove(id)
            .filter(|w| w.user == user)
            .ok_or_else(|| invalid("unknown device writer"))?;
        self.persist(ledger)?;
        Ok(writer.overlap)
    }
}

#[test]
fn device_writers_survive_reopen_and_exclude_conflicting_restores() {
    let root = tempfile::tempdir().unwrap();
    let quota = DeviceQuota::open(root.path()).unwrap();
    let path = |id: &str| vec![(id.to_owned(), Some(vec!["root".to_owned()]))];
    {
        let mut q = quota.lock().unwrap();
        q.enter_writer("alice", "a", path("dir"), false).unwrap();
        q.enter_writer("bob", "b", path("other"), true).unwrap();
        assert!(q.enter_writer("root", "pty", vec![], false).is_err());
        assert!(!q.finish_writer("bob", "b").unwrap());
        q.enter_writer("root", "pty", vec![], false).unwrap();
        assert!(q.finish_writer("bob", "pty").is_err());
        assert!(q.finish_writer("root", "pty").unwrap());
    }
    let mut q = quota.lock().unwrap();
    assert!(q.enter_writer("bob", "restore", path("dir"), true).is_err());
    assert!(q.finish_writer("alice", "a").unwrap());
    q.enter_writer("bob", "restore", path("dir"), true).unwrap();
}

#[test]
fn stale_boot_writers_are_pruned_while_current_boot_writers_block() {
    let root = tempfile::tempdir().unwrap();
    let quota = DeviceQuota::open(root.path()).unwrap();
    let path = |id: &str| vec![(id.to_owned(), Some(vec!["root".to_owned()]))];
    let mut q = quota.lock().unwrap();
    q.enter_writer_with_boot(
        "alice",
        "old-boot",
        path("dir"),
        false,
        Some("boot-1".into()),
    )
    .unwrap();
    // Same boot still blocks overlapping restore.
    assert!(
        q.enter_writer_with_boot("bob", "restore", path("dir"), true, Some("boot-1".into()))
            .is_err()
    );
    // New boot prunes the prior boot's writer and allows restore.
    q.enter_writer_with_boot("bob", "restore", path("dir"), true, Some("boot-2".into()))
        .unwrap();
    assert!(!q.finish_writer("bob", "restore").unwrap());
}

#[test]
fn set_writer_containment_and_prune_writers_remove_only_dead_entries() {
    let root = tempfile::tempdir().unwrap();
    let quota = DeviceQuota::open(root.path()).unwrap();
    let mut q = quota.lock().unwrap();
    q.enter_writer("daemon-root", "dead-id", vec![], false)
        .unwrap();
    q.set_writer_containment("daemon-root", "dead-id", "systemd-scope:dead.scope".into())
        .unwrap();
    q.enter_writer("daemon-root", "live-id", vec![], false)
        .unwrap();
    q.set_writer_containment("daemon-root", "live-id", "systemd-scope:live.scope".into())
        .unwrap();
    let removed = q
        .prune_writers(|info| info.containment.as_deref() == Some("systemd-scope:dead.scope"))
        .unwrap();
    assert_eq!(removed, 1);
    assert!(q.finish_writer("daemon-root", "dead-id").is_err());
    assert!(!q.finish_writer("daemon-root", "live-id").unwrap());
}
