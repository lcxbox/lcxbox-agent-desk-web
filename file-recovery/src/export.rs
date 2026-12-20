//! Deterministic per-entry export packages, chunked reads, entry paging,
//! entry diff material and restore material. A package is identified by the
//! record's revision, which changes with every state or retention change, so
//! hosts can detect a package that changed between chunks.
//!
//! Visibility is decided before any entry table is read: a record is
//! visible while its material is saved, not being discarded, not expired
//! (unknown outcomes keep their material until discarded) and its
//! conversation is not deleted. Export also serves records whose change is
//! still being committed; entry pages and diffs need a settled record, whose
//! entries no longer change.
use super::*;
use std::io::Write;

/// Raw bytes per export chunk; base64 stays below the signaling bounds.
pub const EXPORT_CHUNK_BYTES: usize = 512 * 1024;
const ENTRIES_PAGE: usize = 100;
const CACHED_PACKAGES: usize = 2;
const CACHE_TTL_MS: u64 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportChunk {
    pub package_revision: u64,
    pub total_size: u64,
    pub offset: u64,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntrySummary {
    pub index: u64,
    /// Snapshot root of `rel_path`; 0 for text records.
    pub root: u32,
    pub rel_path: String,
    /// The change that happened; only for succeeded text operations and
    /// completed command snapshots.
    pub change: Option<ChangeKind>,
    /// Text records always; command snapshot entries whose sides are saved.
    pub protected: bool,
    /// Size after the change (before it for a deletion); completed command
    /// snapshots only.
    pub size: Option<u64>,
    pub diff_available: bool,
    /// The previous version is saved and can be exported.
    pub export_available: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntriesPage {
    pub total: u64,
    pub entries: Vec<EntrySummary>,
    pub next_offset: Option<u64>,
    pub record_state: ChangeState,
    /// Display paths of the record's snapshot roots by root index; empty
    /// when none was stored.
    pub root_paths: Vec<Option<String>>,
}

/// Both versions of one diffable entry, decoded under the vault lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryVersions {
    pub index: u64,
    pub root: u32,
    pub rel_path: String,
    pub change: ChangeKind,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// What a restore needs from one backed-up entry. `directory_identity` must
/// match the identity of the directory the worker resolves for the restore.
#[derive(Clone, Debug)]
pub struct EntryMaterial {
    pub record: Record,
    pub entry: Entry,
    pub before: Option<Vec<u8>>,
    pub metadata: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PackageKey {
    /// Record ids and revisions restart in a rebuilt vault.
    vault_instance: String,
    namespace: String,
    recovery_id: String,
    entry: u64,
    revision: u64,
}
struct CachedPackage {
    key: PackageKey,
    bytes: Vec<u8>,
    last_used_ms: u64,
    complete: bool,
}

/// Worker-local LRU of built packages. Each cached package is one export
/// stream; a third concurrent stream is refused as busy (`WouldBlock`) until
/// a stream completes or stays idle past its time to live.
#[derive(Default)]
pub struct ExportCache {
    packages: Vec<CachedPackage>,
    #[cfg(test)]
    pub(crate) builds: u64,
}

impl ExportCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn chunk(
        &mut self,
        key: PackageKey,
        offset: u64,
        now_ms: u64,
        build: impl FnOnce() -> io::Result<Vec<u8>>,
    ) -> io::Result<ExportChunk> {
        let index = match self.packages.iter().position(|package| package.key == key) {
            Some(index) => index,
            None => {
                self.packages.retain(|package| {
                    package.key.namespace != key.namespace
                        || package.key.recovery_id != key.recovery_id
                        || package.key.entry != key.entry
                });
                if self.packages.len() >= CACHED_PACKAGES {
                    let evictable = self
                        .packages
                        .iter()
                        .enumerate()
                        .filter(|(_, package)| {
                            package.complete
                                || now_ms.saturating_sub(package.last_used_ms) >= CACHE_TTL_MS
                        })
                        .min_by_key(|(_, package)| package.last_used_ms)
                        .map(|(index, _)| index);
                    match evictable {
                        Some(index) => {
                            self.packages.remove(index);
                        }
                        None => {
                            return Err(io::Error::new(
                                io::ErrorKind::WouldBlock,
                                "recovery export capacity is busy",
                            ));
                        }
                    }
                }
                #[cfg(test)]
                {
                    self.builds += 1;
                }
                self.packages.push(CachedPackage {
                    key: key.clone(),
                    bytes: build()?,
                    last_used_ms: now_ms,
                    complete: false,
                });
                self.packages.len() - 1
            }
        };
        let package = &mut self.packages[index];
        let total = package.bytes.len() as u64;
        if offset > total {
            return Err(invalid("recovery export offset exceeds the package"));
        }
        let end = (offset as usize + EXPORT_CHUNK_BYTES).min(package.bytes.len());
        package.last_used_ms = now_ms;
        package.complete = end == package.bytes.len();
        Ok(ExportChunk {
            package_revision: key.revision,
            total_size: total,
            offset,
            data: package.bytes[offset as usize..end].to_vec(),
        })
    }
}

fn expired(record: &Record, now_ms: u64) -> bool {
    record.expires_at_ms <= now_ms
        && (record.kind == RecordKind::CommandSnapshot
            || record.change != ChangeState::OutcomeUnknown)
}

impl LockedVault {
    /// A record whose material the caller may see; failures carry no other
    /// scope's data. `None` scope and conversation are the local owner's view.
    pub(crate) fn visible_record(
        &self,
        scope: Option<&Scope>,
        conversation: Option<&str>,
        id: &str,
        now_ms: u64,
    ) -> io::Result<&Record> {
        if !valid_id(id) {
            return Err(invalid("invalid recovery id"));
        }
        let record = self
            .ledger
            .records
            .get(id)
            .filter(|r| {
                scope.is_none_or(|scope| &r.scope == scope)
                    && conversation.is_none_or(|conversation| r.conversation == conversation)
                    && !self.is_deleted(&r.scope, &r.conversation)
            })
            .ok_or_else(|| export_error(ExportError::Unavailable))?;
        if record.material == MaterialState::Purged {
            return Err(export_error(ExportError::Cleaned));
        }
        if record.discard_requested {
            return Err(export_error(ExportError::Cleaning));
        }
        if expired(record, now_ms) {
            return Err(export_error(ExportError::Expired));
        }
        Ok(record)
    }

    /// Exportable material: a visible record whose backup was written. A
    /// change still being committed keeps its previous versions exportable.
    pub(crate) fn exportable(
        &self,
        scope: Option<&Scope>,
        conversation: Option<&str>,
        id: &str,
        now_ms: u64,
    ) -> io::Result<&Record> {
        let record = self.visible_record(scope, conversation, id, now_ms)?;
        if matches!(
            record.change,
            ChangeState::Preparing | ChangeState::SnapshotPending
        ) {
            return Err(export_error(ExportError::Preparing));
        }
        Ok(record)
    }

    /// A visible record that is no longer in flight, so its entries no
    /// longer change.
    fn stable_record(
        &self,
        scope: Option<&Scope>,
        conversation: Option<&str>,
        id: &str,
        now_ms: u64,
    ) -> io::Result<&Record> {
        let record = self.visible_record(scope, conversation, id, now_ms)?;
        if record.in_flight() {
            return Err(export_error(ExportError::Preparing));
        }
        Ok(record)
    }

    /// The change an entry made: derived from the saved versions of a
    /// succeeded text operation, recorded by a completed command snapshot,
    /// unknown otherwise.
    fn entry_change(record: &Record, entry: &Entry) -> Option<ChangeKind> {
        match (record.kind, record.change) {
            (kind, ChangeState::Succeeded) if kind.is_text() => {
                match (&entry.before, &entry.after) {
                    (Some(_), Some(_)) => Some(ChangeKind::Modified),
                    (Some(_), None) => Some(ChangeKind::Deleted),
                    (None, Some(_)) => Some(ChangeKind::Added),
                    (None, None) => None,
                }
            }
            (RecordKind::CommandSnapshot, ChangeState::Completed) => {
                entry.change.as_ref().map(|change| change.kind)
            }
            (RecordKind::CommandRestore, ChangeState::Succeeded) => entry
                .change
                .as_ref()
                .filter(|change| change.protected)
                .map(|change| change.kind),
            _ => None,
        }
    }

    /// A settled record's entry has a diff when its change is known and the
    /// versions that change needs are saved.
    fn diffable(record: &Record, entry: &Entry) -> Option<ChangeKind> {
        let change = Self::entry_change(record, entry)?;
        let saved = match change {
            ChangeKind::Modified => entry.before.is_some() && entry.after.is_some(),
            ChangeKind::Added => entry.after.is_some(),
            ChangeKind::Deleted => entry.before.is_some(),
        };
        saved.then_some(change)
    }

    /// Fail with `Expired` when the record expired by `now_ms`; for hosts
    /// that recheck a deadline before delivering what they read under this
    /// lock.
    pub fn ensure_unexpired(&self, id: &str, now_ms: u64) -> io::Result<()> {
        let record = self
            .ledger
            .records
            .get(id)
            .ok_or_else(|| export_error(ExportError::Unavailable))?;
        if expired(record, now_ms) {
            return Err(export_error(ExportError::Expired));
        }
        Ok(())
    }

    /// Material of one entry for an in-place restore. Content is decoded from
    /// published objects without rehashing.
    pub fn entry_material(
        &self,
        scope: &Scope,
        conversation: &str,
        id: &str,
        entry: u64,
        now_ms: u64,
    ) -> io::Result<EntryMaterial> {
        let record = self.exportable(Some(scope), Some(conversation), id, now_ms)?;
        let namespace = record.namespace();
        let entry = self.entry(record, entry)?;
        let before = entry
            .before
            .as_ref()
            .map(|before| self.read_object(&namespace, before))
            .transpose()?;
        let metadata = entry
            .metadata
            .as_ref()
            .map(|sha| self.read_object(&namespace, &ObjRef::full(sha.clone())))
            .transpose()?;
        let metadata = match metadata {
            None => entry
                .attributes
                .as_ref()
                .map(serde_json::to_vec)
                .transpose()?,
            some => some,
        };
        Ok(EntryMaterial {
            record: record.clone(),
            entry,
            before,
            metadata,
        })
    }

    /// One page of a settled record's entries from `offset`.
    pub fn query_entries(
        &self,
        scope: &Scope,
        conversation: &str,
        id: &str,
        offset: u64,
        now_ms: u64,
    ) -> io::Result<EntriesPage> {
        self.entries_page(Some(scope), Some(conversation), id, offset, now_ms)
    }

    /// Original-OS-user view of `query_entries` across credential domains.
    pub fn local_entries(&self, id: &str, offset: u64, now_ms: u64) -> io::Result<EntriesPage> {
        self.entries_page(None, None, id, offset, now_ms)
    }

    fn entries_page(
        &self,
        scope: Option<&Scope>,
        conversation: Option<&str>,
        id: &str,
        offset: u64,
        now_ms: u64,
    ) -> io::Result<EntriesPage> {
        let record = self.stable_record(scope, conversation, id, now_ms)?;
        let total = record.entry_count();
        if offset > total {
            return Err(invalid("recovery entry offset exceeds the record"));
        }
        let (entries, root_paths) = match &record.entries {
            Entries::Table { .. } => {
                let table = self.table(record)?;
                (table.entries, table.root_paths)
            }
            Entries::Inline { .. } | Entries::PreRun { .. } => {
                (self.entry_table(record)?, Vec::new())
            }
        };
        let completed_snapshot =
            record.kind == RecordKind::CommandSnapshot && record.change == ChangeState::Completed;
        let entries: Vec<EntrySummary> = entries
            .into_iter()
            .enumerate()
            .skip(offset as usize)
            .take(ENTRIES_PAGE)
            .map(|(index, entry)| EntrySummary {
                index: index as u64,
                root: entry.root,
                change: Self::entry_change(record, &entry),
                protected: match record.kind {
                    RecordKind::CommandRestore if record.change != ChangeState::Succeeded => false,
                    RecordKind::CommandSnapshot | RecordKind::CommandRestore => {
                        entry.change.as_ref().is_some_and(|change| change.protected)
                    }
                    RecordKind::TextCreate => record.change == ChangeState::Succeeded,
                    RecordKind::TextEdit | RecordKind::TextDelete | RecordKind::TextRestore => true,
                },
                size: entry
                    .change
                    .as_ref()
                    .filter(|change| {
                        completed_snapshot
                            || record.kind == RecordKind::CommandRestore
                                && record.change == ChangeState::Succeeded
                                && change.protected
                    })
                    .map(|change| change.size),
                diff_available: Self::diffable(record, &entry).is_some(),
                export_available: entry.before.is_some(),
                rel_path: entry.rel_path,
            })
            .collect();
        let next = offset + entries.len() as u64;
        Ok(EntriesPage {
            total,
            entries,
            next_offset: (next < total).then_some(next),
            record_state: record.change,
            root_paths,
        })
    }

    /// Both versions of a diffable entry of a settled record.
    pub fn entry_versions(
        &self,
        scope: &Scope,
        conversation: &str,
        id: &str,
        entry: u64,
        now_ms: u64,
    ) -> io::Result<EntryVersions> {
        self.versions(Some(scope), Some(conversation), id, entry, now_ms)
    }

    /// Original-OS-user view of `entry_versions` across credential domains.
    pub fn local_entry_versions(
        &self,
        id: &str,
        entry: u64,
        now_ms: u64,
    ) -> io::Result<EntryVersions> {
        self.versions(None, None, id, entry, now_ms)
    }

    fn versions(
        &self,
        scope: Option<&Scope>,
        conversation: Option<&str>,
        id: &str,
        index: u64,
        now_ms: u64,
    ) -> io::Result<EntryVersions> {
        let record = self.stable_record(scope, conversation, id, now_ms)?;
        let entry = self.entry(record, index)?;
        let change = Self::diffable(record, &entry).ok_or_else(|| {
            io::Error::new(io::ErrorKind::Unsupported, "recovery entry has no diff")
        })?;
        let namespace = record.namespace();
        let text = |object: &Option<ObjRef>| {
            object
                .as_ref()
                .map(|object| {
                    String::from_utf8(self.read_object(&namespace, object)?)
                        .map_err(|_| invalid("recovery text is corrupt"))
                })
                .transpose()
        };
        Ok(EntryVersions {
            index,
            root: entry.root,
            change,
            before: text(&entry.before)?,
            after: text(&entry.after)?,
            rel_path: entry.rel_path,
        })
    }

    /// One chunk of an entry's package. Every chunk revalidates availability;
    /// the package bytes come from the worker cache while its revision holds.
    #[allow(clippy::too_many_arguments)]
    pub fn export_chunk(
        &self,
        cache: &mut ExportCache,
        scope: &Scope,
        conversation: &str,
        id: &str,
        entry: u64,
        offset: u64,
        now_ms: u64,
    ) -> io::Result<ExportChunk> {
        self.export_chunk_inner(
            cache,
            Some(scope),
            Some(conversation),
            id,
            entry,
            offset,
            now_ms,
        )
    }

    /// Authenticated local OS owner may retrieve old credential-domain material.
    pub fn export_local_chunk(
        &self,
        cache: &mut ExportCache,
        id: &str,
        entry: u64,
        offset: u64,
        now_ms: u64,
    ) -> io::Result<ExportChunk> {
        self.export_chunk_inner(cache, None, None, id, entry, offset, now_ms)
    }

    #[allow(clippy::too_many_arguments)]
    fn export_chunk_inner(
        &self,
        cache: &mut ExportCache,
        scope: Option<&Scope>,
        conversation: Option<&str>,
        id: &str,
        entry: u64,
        offset: u64,
        now_ms: u64,
    ) -> io::Result<ExportChunk> {
        let record = self.exportable(scope, conversation, id, now_ms)?;
        if entry >= record.entry_count() {
            return Err(invalid("recovery entry is unavailable"));
        }
        let key = PackageKey {
            vault_instance: self.vault_instance_id().to_owned(),
            namespace: record.namespace(),
            recovery_id: record.id.clone(),
            entry,
            revision: record.revision,
        };
        cache.chunk(key, offset, now_ms, || self.package(record, entry))
    }

    /// Fixed archive names prevent original paths from controlling extraction.
    /// The same record revision always yields the same bytes.
    pub(crate) fn package(&self, record: &Record, index: u64) -> io::Result<Vec<u8>> {
        let namespace = record.namespace();
        let entry = self.entry(record, index)?;
        let before = entry
            .before
            .as_ref()
            .ok_or_else(|| export_error(ExportError::Unavailable))?;
        let content = self.read_object(&namespace, before)?;
        let filesystem: serde_json::Value = match &entry.metadata {
            Some(sha) => {
                serde_json::from_slice(&self.read_object(&namespace, &ObjRef::full(sha.clone()))?)
                    .map_err(|_| invalid("backup metadata is unavailable"))?
            }
            None => serde_json::to_value(&entry.attributes)?,
        };
        let manifest = serde_json::json!({
            "recovery_id": record.id,
            "entry": index,
            "file_name": entry.rel_path,
            "created_at_unix_ms": record.created_at_ms,
            "expires_at_unix_ms": record.expires_at_ms,
            "content_sha256": before.sha256,
            "after_sha256": entry.after.as_ref().map(|after| &after.sha256),
            "change_state": record.change,
            "filesystem": filesystem,
            "restoration": "Content and metadata export only; no automatic restoration of ownership, ACLs, or the original path."
        });
        let mut archive = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default())
            .unix_permissions(0o600);
        archive
            .start_file("before.txt", options)
            .map_err(io::Error::other)?;
        archive.write_all(&content)?;
        archive
            .start_file("metadata.json", options)
            .map_err(io::Error::other)?;
        archive.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
        Ok(archive.finish().map_err(io::Error::other)?.into_inner())
    }
}
