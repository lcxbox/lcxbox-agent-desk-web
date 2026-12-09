//! Recovery targets for text operations, command snapshots and previous restores.
//! A batch backs up the observed bytes before its first write. Finalization
//! retains the displaced content of confirmed and uncertain writes, and only
//! confirmed members become targets of the next restore. A worker that exits
//! after commit intent leaves its backup available for inspection.
use super::*;
use backup::Annotation;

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

pub struct RestoreRequest<'a> {
    pub scope: Scope,
    pub conversation: &'a str,
    pub operation: &'a str,
    pub generation: &'a str,
    /// The source record selected by this operation.
    pub source: &'a str,
    /// Files whose current state matched the approved expectation, in any order.
    pub files: Vec<RestoreFile<'a>>,
    pub now_ms: u64,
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
        if !restorable || record.expires_at_ms <= now_ms {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the selected changes cannot be restored",
            ));
        }
        Ok(record)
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
        for (index, entry) in self.entry_table(record)?.into_iter().enumerate() {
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
                path: entry.rel_path,
                kind,
                expected_sha256: entry.after.map(|object| object.sha256),
                restored_sha256: entry.before.map(|object| object.sha256),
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
        let source = self.restore_source(
            &request.scope,
            request.conversation,
            request.source,
            request.now_ms,
        )?;
        let roots = source.restore_roots();
        let text = source.kind.is_text();
        let directory_identity = source.directory_identity.clone();
        let table = self.entry_table(source)?;
        let mut paths = Vec::with_capacity(request.files.len());
        let mut annotations = Vec::with_capacity(request.files.len());
        for file in &request.files {
            let entry = table
                .get(file.index as usize)
                .filter(|entry| {
                    text || entry.change.as_ref().is_some_and(|change| change.protected)
                })
                .ok_or_else(|| invalid("recovery entry is unavailable"))?;
            let kind = change_kind(file.current.is_some(), file.restored.is_some())?;
            if file.restored.is_some() != entry.before.is_some()
                || paths
                    .iter()
                    .any(|(root, path)| *root == entry.root && path == &entry.rel_path)
            {
                return Err(invalid("restore file does not match its recorded change"));
            }
            let identity = &roots[entry.root as usize].directory_identity;
            annotations.push((
                entry.root,
                lineage(identity, &entry.rel_path),
                RecordedChange {
                    kind,
                    before_sha256: file.current.map(hash),
                    after_sha256: file.restored.map(hash),
                    size: file
                        .restored
                        .or(file.current)
                        .map_or(0, |raw| raw.len() as u64),
                    protected: true,
                },
            ));
            paths.push((entry.root, entry.rel_path.clone()));
        }
        let backup = BackupRequest {
            scope: request.scope,
            conversation: request.conversation,
            operation: request.operation,
            generation: request.generation,
            kind: RecordKind::CommandRestore,
            directory_identity: &directory_identity,
            entries: request
                .files
                .iter()
                .zip(&paths)
                .map(|(file, (_, path))| EntryInput {
                    rel_path: path,
                    before: file.current,
                    after: file.restored,
                    metadata: file.metadata,
                })
                .collect(),
            transaction: None,
            now_ms: request.now_ms,
        };
        let encoded = self.encode(&backup)?;
        let annotation = Annotation {
            snapshot: SnapshotState {
                roots: roots
                    .into_iter()
                    .map(|root| SnapshotRootState {
                        directory_identity: root.directory_identity,
                        baseline: None,
                        manifest: None,
                    })
                    .collect(),
                batches: Vec::new(),
                started_at_ms: request.now_ms,
                finished_at_ms: None,
            },
            entries: annotations,
        };
        self.backup_annotated(backup, encoded, expected_epoch, reserve, Some(annotation))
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
        let entries = self.entry_table(&record)?;
        if entries.len() != applied.len() {
            return Err(invalid("restore results do not match the record"));
        }
        let has_unknown = applied.contains(&RestoreSettlement::Unknown);
        let confirmed = applied.contains(&RestoreSettlement::Restored);
        let kept: Vec<Entry> = entries
            .into_iter()
            .zip(applied)
            .filter_map(|(mut entry, applied)| match applied {
                RestoreSettlement::Restored => Some(entry),
                RestoreSettlement::Unchanged => None,
                RestoreSettlement::Unknown => {
                    entry.change.as_mut().expect("restore entry").protected = false;
                    Some(entry)
                }
            })
            .collect();
        if kept.is_empty() {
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
        if kept.len() != applied.len() || has_unknown {
            let (table, frame) = Self::table_storage(&EntryTable {
                entries: kept,
                ..EntryTable::default()
            })?;
            let (sha, frame) = frame.unwrap();
            let namespace = record.namespace();
            if self.stored_chain(&namespace, &sha)?.is_none() {
                let written = self.publish(&namespace, &sha, &frame)?;
                self.ledger.records.get_mut(id).unwrap().published_bytes += written;
            }
            self.ledger.records.get_mut(id).unwrap().entries = table;
        }
        let record = self.ledger.records.get_mut(id).unwrap();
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
