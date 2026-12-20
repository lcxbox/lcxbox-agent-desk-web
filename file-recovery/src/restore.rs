//! Recovery targets for text operations, command snapshots and previous restores.
//! A batch backs up the observed bytes before its first write. Finalization
//! retains the displaced content of confirmed and uncertain writes, and only
//! confirmed members become targets of the next restore. A worker that exits
//! after commit intent leaves its backup available for inspection.
use super::*;
use backup::PreparedBackup;

/// Fixed-width serialized slots are reserved before the first mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum MemberState {
    #[serde(rename = "p")]
    Prepared,
    #[serde(rename = "i")]
    Intent,
    #[serde(rename = "r")]
    Restored,
    #[serde(rename = "u")]
    Unchanged,
    #[serde(rename = "x")]
    Unknown,
}

impl From<RestoreSettlement> for MemberState {
    fn from(value: RestoreSettlement) -> Self {
        match value {
            RestoreSettlement::Restored => Self::Restored,
            RestoreSettlement::Unchanged => Self::Unchanged,
            RestoreSettlement::Unknown => Self::Unknown,
        }
    }
}

impl Record {
    pub(crate) fn restore_states(&self) -> &[MemberState] {
        self.snapshot
            .as_ref()
            .map_or(&[], |s| s.restore_states.as_slice())
    }
}

/// One restorable change of a record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreTarget {
    /// Entry index; `entry_material` returns its before content.
    pub index: u64,
    pub root: u32,
    /// Identity of the root directory the change was recorded in.
    pub directory_identity: String,
    pub path: String,
    pub kind: ChangeKind,
    /// The original edit or deletion did not report a verified result.
    pub requires_overwrite: bool,
    /// The current file must have this hash (`None`: it must be absent).
    pub expected_sha256: Option<String>,
    /// Hash of the content the restore writes (`None`: the file is removed).
    pub restored_sha256: Option<String>,
}

pub struct RestoreRequest<'a, T = RestoreFile<'a>> {
    pub scope: Scope,
    pub conversation: &'a str,
    pub operation: &'a str,
    pub generation: &'a str,
    /// The source record selected by this operation.
    pub source: &'a str,
    /// Files whose current state matched the approved expectation, in any order.
    pub files: Vec<T>,
    pub now_ms: u64,
}

/// Version and sizes retained between the selection and publication passes.
pub struct RestoreSelection {
    index: u64,
    current: Option<String>,
    restored: Option<String>,
    metadata: Option<String>,
    size: u64,
}

pub struct RestoreContents {
    pub current: Option<Vec<u8>>,
    pub metadata: Option<Vec<u8>>,
}

impl RestoreContents {
    fn frame(&self, metadata: bool, expected: &str) -> io::Result<Vec<u8>> {
        let raw = if metadata {
            &self.metadata
        } else {
            &self.current
        };
        let raw = raw
            .as_deref()
            .filter(|bytes| hash(bytes) == expected)
            .ok_or_else(|| invalid("file changed before backup"))?;
        object::encode_full(raw)
    }
}

pub struct RestoreFile<'a> {
    /// `RestoreTarget::index` in the source record.
    pub index: u64,
    /// The content being replaced or removed (`None` when it is absent).
    pub current: Option<&'a [u8]>,
    /// The content to write back (`None` when the file is removed).
    pub restored: Option<&'a [u8]>,
    /// Metadata of the current file for a subsequent inverse restore.
    pub metadata: Option<&'a [u8]>,
}

impl RestoreFile<'_> {
    pub fn select(&self) -> io::Result<RestoreSelection> {
        if self.current.is_some_and(|b| b.len() > MAX_TEXT_BYTES)
            || self.restored.is_some_and(|b| b.len() > MAX_TEXT_BYTES)
            || self.metadata.is_some_and(|b| b.len() > MAX_METADATA_BYTES)
        {
            return Err(invalid("restore member too large"));
        }
        Ok(RestoreSelection {
            index: self.index,
            current: self.current.map(hash),
            restored: self.restored.map(hash),
            metadata: self.metadata.map(hash),
            size: self.restored.or(self.current).map_or(0, |b| b.len() as u64),
        })
    }
}
fn change_kind(before: bool, after: bool) -> io::Result<ChangeKind> {
    match (before, after) {
        (true, true) => Ok(ChangeKind::Modified),
        (true, false) => Ok(ChangeKind::Deleted),
        (false, true) => Ok(ChangeKind::Added),
        (false, false) => Err(invalid("an absent file cannot be removed")),
    }
}

impl Record {
    fn restore_roots(&self) -> Vec<SnapshotRootState> {
        if let Some(snapshot) = &self.snapshot {
            return snapshot.roots.clone();
        }
        vec![SnapshotRootState {
            directory_identity: self.directory_identity.clone(),
            baseline: None,
            manifest: None,
        }]
    }
}

/// Only confirmed writes are eligible for a subsequent restore.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RestoreSettlement {
    Restored,
    Unchanged,
    Unknown,
}

impl LockedVault {
    fn restore_source(
        &self,
        scope: &Scope,
        conversation: &str,
        id: &str,
        now_ms: u64,
    ) -> io::Result<&Record> {
        let record = self.exportable(Some(scope), Some(conversation), id, now_ms)?;
        let restorable = matches!(
            (record.kind, record.change),
            (RecordKind::CommandSnapshot, ChangeState::Completed)
                | (
                    RecordKind::CommandRestore,
                    ChangeState::Succeeded | ChangeState::OutcomeUnknown
                )
                | (
                    RecordKind::TextCreate
                        | RecordKind::TextEdit
                        | RecordKind::TextDelete
                        | RecordKind::TextRestore,
                    ChangeState::Succeeded
                )
                | (
                    RecordKind::TextEdit | RecordKind::TextDelete,
                    ChangeState::OutcomeUnknown | ChangeState::CommitIntent
                )
        );
        if record
            .participation()
            .is_some_and(|input| input.overlap || input.device_pending)
            || !restorable
            || (record.kind == RecordKind::CommandRestore
                && record
                    .snapshot
                    .as_ref()
                    .is_none_or(|s| s.finished_at_ms.is_none()))
            || record.expires_at_ms <= now_ms
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the selected changes cannot be restored",
            ));
        }
        Ok(record)
    }

    fn selected_table<'a>(&'a self, record: &Record) -> io::Result<std::borrow::Cow<'a, [Entry]>> {
        if self.restore_source_table.get().is_none() {
            let _ = self.restore_source_table.set((
                record.id.clone(),
                record.revision,
                self.entry_table(record)?,
            ));
        }
        if let Some((id, revision, entries)) = self.restore_source_table.get()
            && id == &record.id
            && *revision == record.revision
        {
            return Ok(std::borrow::Cow::Borrowed(entries));
        }
        self.entry_table(record).map(std::borrow::Cow::Owned)
    }

    /// Protected changes, limited to exact root/path pairs when supplied.
    pub fn restore_targets(
        &self,
        scope: &Scope,
        conversation: &str,
        id: &str,
        paths: Option<&[(u32, &str)]>,
        now_ms: u64,
    ) -> io::Result<Vec<RestoreTarget>> {
        let record = self.restore_source(scope, conversation, id, now_ms)?;
        let roots = record.restore_roots();
        let mut targets = Vec::new();
        for (index, entry) in self.selected_table(record)?.iter().enumerate() {
            let selected = paths.is_none_or(|paths| {
                paths
                    .iter()
                    .any(|(root, path)| *root == entry.root && *path == entry.rel_path)
            });
            let Some(root) = roots.get(entry.root as usize) else {
                return Err(invalid("recovery snapshot record is corrupt"));
            };
            if !selected
                || !record.kind.is_text()
                    && !entry.change.as_ref().is_some_and(|change| change.protected)
            {
                continue;
            }
            let kind = change_kind(entry.before.is_some(), entry.after.is_some())?;
            targets.push(RestoreTarget {
                index: index as u64,
                root: entry.root,
                directory_identity: root.directory_identity.clone(),
                path: entry.rel_path.clone(),
                kind,
                expected_sha256: entry.after.as_ref().map(|object| object.sha256.clone()),
                restored_sha256: entry.before.as_ref().map(|object| object.sha256.clone()),
                requires_overwrite: record.kind.is_text()
                    && matches!(
                        record.change,
                        ChangeState::OutcomeUnknown | ChangeState::CommitIntent
                    ),
            });
        }
        Ok(targets)
    }

    /// Back up the approved current bytes under the roots of the source record.
    pub fn begin_restore(
        &mut self,
        request: RestoreRequest<'_>,
        expected_epoch: u64,
        reserve: impl FnMut(&Record, u64) -> io::Result<()>,
    ) -> io::Result<Record> {
        let files = request.files;
        self.begin_restore_streamed(
            RestoreRequest {
                scope: request.scope,
                conversation: request.conversation,
                operation: request.operation,
                generation: request.generation,
                source: request.source,
                now_ms: request.now_ms,
                files: files
                    .iter()
                    .map(RestoreFile::select)
                    .collect::<io::Result<_>>()?,
            },
            expected_epoch,
            reserve,
            |index| {
                Ok(RestoreContents {
                    current: files[index].current.map(<[u8]>::to_vec),
                    metadata: files[index].metadata.map(<[u8]>::to_vec),
                })
            },
        )
    }

    /// Reuse the source record's immutable before objects. Only new displaced
    /// bytes and metadata are loaded, one member at a time under this lock.
    pub fn begin_restore_streamed(
        &mut self,
        request: RestoreRequest<'_, RestoreSelection>,
        expected_epoch: u64,
        reserve: impl FnMut(&Record, u64) -> io::Result<()>,
        mut load: impl FnMut(usize) -> io::Result<RestoreContents>,
    ) -> io::Result<Record> {
        use std::collections::HashSet;
        self.require_execution_epoch(expected_epoch)?;
        identity(request.generation)?;
        identity(request.operation)?;
        if request.files.is_empty() || request.files.len() > MAX_RECORD_ENTRIES {
            return Err(invalid("invalid restore count"));
        }
        let source = self.restore_source(
            &request.scope,
            request.conversation,
            request.source,
            request.now_ms,
        )?;
        let roots = source.restore_roots();
        let directory_identity = source.directory_identity.clone();
        let table = self.selected_table(source)?;
        let namespace = request.scope.namespace();
        let live = self.live_objects(&namespace, None)?;
        let mut selected = HashSet::new();
        let mut entries = Vec::with_capacity(request.files.len());
        let mut pending = HashSet::new();
        let mut planned_bytes = 0;
        for (position, file) in request.files.iter().enumerate() {
            let entry = table
                .get(file.index as usize)
                .filter(|e| source.kind.is_text() || e.change.as_ref().is_some_and(|c| c.protected))
                .ok_or_else(|| invalid("recovery entry unavailable"))?;
            if !selected.insert(file.index)
                || entry.before.as_ref().map(|v| &v.sha256) != file.restored.as_ref()
            {
                return Err(invalid("restore file does not match its recorded change"));
            }
            let kind = change_kind(file.current.is_some(), file.restored.is_some())?;
            let mut bytes = None;
            for (sha, metadata) in [(&file.current, false), (&file.metadata, true)] {
                let Some(sha) = sha else { continue };
                if live.contains_key(sha) || !pending.insert(sha.clone()) {
                    continue;
                }
                if bytes.is_none() {
                    bytes = Some(load(position)?)
                }
                let frame = bytes.as_ref().unwrap().frame(metadata, sha)?;
                planned_bytes += round_block(frame.len() as u64);
            }
            entries.push(Entry {
                root: entry.root,
                rel_path: entry.rel_path.clone(),
                attributes: None,
                lineage: lineage(
                    &roots[entry.root as usize].directory_identity,
                    &entry.rel_path,
                ),
                before: file.current.as_ref().map(|sha| ObjRef {
                    sha256: sha.clone(),
                    bases: live.get(sha).cloned().unwrap_or_default(),
                }),
                after: entry.before.clone(),
                metadata: file.metadata.clone(),
                change: Some(RecordedChange {
                    kind,
                    before_sha256: file.current.clone(),
                    after_sha256: file.restored.clone(),
                    size: file.size,
                    protected: true,
                }),
            });
        }
        let snapshot = SnapshotState {
            input: None,
            restore_states: vec![MemberState::Prepared; entries.len()],
            roots: roots
                .into_iter()
                .map(|r| SnapshotRootState {
                    directory_identity: r.directory_identity,
                    baseline: None,
                    manifest: None,
                })
                .collect(),
            batches: vec![],
            started_at_ms: request.now_ms,
            finished_at_ms: None,
        };
        let backup = BackupRequest {
            scope: request.scope,
            conversation: request.conversation,
            operation: request.operation,
            generation: request.generation,
            kind: RecordKind::CommandRestore,
            directory_identity: &directory_identity,
            entries: vec![],
            transaction: None,
            now_ms: request.now_ms,
        };
        let (storage, table_frame) = Self::entries_storage(entries.clone())?;
        self.commit_backup(
            &backup,
            PreparedBackup {
                entries,
                planned_bytes,
                snapshot: Some(snapshot),
            },
            reserve,
            |vault, _, _, _| {
                let mut total = 0;
                for (position, file) in request.files.iter().enumerate() {
                    let mut bytes = None;
                    for (sha, metadata) in [(&file.current, false), (&file.metadata, true)] {
                        let Some(sha) = sha else { continue };
                        if !pending.remove(sha) {
                            continue;
                        }
                        if bytes.is_none() {
                            bytes = Some(load(position)?)
                        }
                        let frame = bytes.as_ref().unwrap().frame(metadata, sha)?;
                        total += vault.publish(&namespace, sha, &frame)?;
                    }
                }
                if let Some((sha, frame)) = table_frame {
                    total += vault.publish(&namespace, &sha, &frame)?;
                }
                Ok((storage, total))
            },
        )
    }

    /// Persist the per-file boundary before and after its visible change.
    pub fn record_restore_step(
        &mut self,
        scope: &Scope,
        id: &str,
        index: usize,
        result: Option<RestoreSettlement>,
    ) -> io::Result<()> {
        let record = self
            .ledger
            .records
            .get_mut(id)
            .filter(|r| {
                &r.scope == scope
                    && r.change == ChangeState::CommitIntent
                    && r.kind == RecordKind::CommandRestore
            })
            .ok_or_else(|| invalid("restore is not committing"))?;
        let state = record
            .snapshot
            .as_mut()
            .and_then(|s| s.restore_states.get_mut(index))
            .ok_or_else(|| invalid("restore entry unavailable"))?;
        *state = match (*state, result) {
            (MemberState::Prepared, None) => MemberState::Intent,
            (MemberState::Intent, Some(outcome)) => outcome.into(),
            _ => return Err(invalid("restore member already committed")),
        };
        record.revision += 1;
        self.persist()
    }

    /// Keep confirmed writes available for undo. Preserve the saved bytes of
    /// uncertain writes for inspection and drop entries that were never changed.
    pub fn finish_restore(
        &mut self,
        scope: &Scope,
        id: &str,
        applied: &[RestoreSettlement],
        now_ms: u64,
    ) -> io::Result<Record> {
        let record = self
            .ledger
            .records
            .get(id)
            .filter(|record| {
                &record.scope == scope
                    && record.kind == RecordKind::CommandRestore
                    && record.change == ChangeState::CommitIntent
            })
            .ok_or_else(|| invalid("recovery operation unavailable"))?
            .clone();
        if record.restore_states().len() != applied.len() {
            return Err(invalid("restore results do not match the record"));
        }
        let has_unknown = applied.contains(&RestoreSettlement::Unknown);
        let confirmed = applied.contains(&RestoreSettlement::Restored);
        if !confirmed && !has_unknown {
            let previous = self.ledger.records[id].clone();
            let record = self.ledger.records.get_mut(id).unwrap();
            record.expires_at_ms = now_ms.min(record.expires_at_ms);
            if let Err(err) = self.finish(scope, id, ChangeState::Aborted) {
                self.ledger.records.insert(id.into(), previous);
                return Err(err);
            }
            return Ok(self.ledger.records[id].clone());
        }
        let previous = self.ledger.records[id].clone();
        let record = self.ledger.records.get_mut(id).unwrap();
        for (slot, outcome) in record
            .snapshot
            .as_mut()
            .unwrap()
            .restore_states
            .iter_mut()
            .zip(applied)
        {
            *slot = (*outcome).into();
        }
        record.snapshot.as_mut().unwrap().finished_at_ms = Some(now_ms);
        if let Err(err) = Self::rebill(record) {
            self.ledger.records.insert(id.into(), previous);
            return Err(err);
        }
        let outcome = if has_unknown || !confirmed {
            ChangeState::OutcomeUnknown
        } else {
            ChangeState::Succeeded
        };
        if let Err(err) = self.finish(scope, id, outcome) {
            self.ledger.records.insert(id.into(), previous);
            return Err(err);
        }
        Ok(self.ledger.records[id].clone())
    }
}
