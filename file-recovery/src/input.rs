//! Durable membership of an input snapshot. Open directories and ignore
//! matchers stay with the preparing executor; only it may rescan.
use super::*;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Participation {
    pub seq: u64,
    /// Frozen root references for replaying an already completed report.
    pub report_roots: Option<String>,
    /// Directory identities only. Missing ancestry cannot establish disjointness.
    pub ancestors: Option<Vec<String>>,
    pub sealed: bool,
    pub ran: bool,
    pub overlap: bool,
    pub device_pending: bool,
    pub active: BTreeSet<String>,
    pub exited: BTreeSet<String>,
    pub net: Option<WorkspaceDelta>,
}
impl Participation {
    pub(crate) fn new(
        seq: u64,
        ancestors: Option<Vec<String>>,
        report_roots: Option<String>,
    ) -> Self {
        Self {
            seq,
            ancestors,
            sealed: false,
            ran: false,
            overlap: false,
            device_pending: report_roots.is_some(),
            report_roots,
            active: BTreeSet::new(),
            exited: BTreeSet::new(),
            net: None,
        }
    }
    pub fn ready(&self) -> bool {
        self.sealed && self.active.is_empty()
    }
}

impl Record {
    pub fn participation(&self) -> Option<&Participation> {
        self.snapshot.as_ref()?.input.as_ref()
    }
    fn participation_mut(&mut self) -> Option<&mut Participation> {
        self.snapshot.as_mut()?.input.as_mut()
    }
}

impl LockedVault {
    /// The terminal report cannot authorize a restore until both local
    /// and device-wide participants have been accounted for.
    pub fn confirm_device_writers(
        &mut self,
        scope: &Scope,
        id: &str,
        overlap: bool,
    ) -> io::Result<bool> {
        let Some(record) = self
            .ledger
            .records
            .get_mut(id)
            .filter(|r| &r.scope == scope)
        else {
            // Unchanged snapshots release their record immediately.
            return Ok(overlap);
        };
        let input = record
            .participation_mut()
            .ok_or_else(|| invalid("input record required"))?;
        input.overlap |= overlap;
        input.device_pending = false;
        let result = input.overlap;
        record.revision += 1;
        Self::rebill(record)?;
        self.persist()?;
        Ok(result)
    }

    pub fn snapshot_changes(&self, record: &Record) -> io::Result<Vec<FileChange>> {
        Ok(self
            .entry_table(record)?
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| FileChange::from_entry(index as u64, entry))
            .collect())
    }

    pub fn require_open_input(
        &self,
        scope: &Scope,
        conversation: &str,
        seq: u64,
    ) -> io::Result<()> {
        if seq == 0
            || self
                .ledger
                .sealed_inputs
                .get(&scope.key(conversation))
                .is_some_and(|last| seq <= *last)
        {
            return Err(invalid("input already sealed"));
        }
        Ok(())
    }

    /// The same OS identity may have concurrent work from different upstreams.
    pub(crate) fn observe_overlap(&mut self, next: &mut Record) -> io::Result<()> {
        let Some(seq) = next.participation().map(|i| i.seq) else {
            return Ok(());
        };
        if let Some(boot) = crate::clock_guard::current_boot_id() {
            self.prune_outside_writers_for_boot(&boot);
        }
        let ancestors = &next.participation().unwrap().ancestors;
        let roots = next.snapshot.as_ref().unwrap().roots.clone();
        let mut overlap = self.ledger.outside_writers.values().any(|writer| {
            roots.iter().any(|root| {
                writer.intersects(
                    &next.scope.os_user,
                    &root.directory_identity,
                    ancestors.as_deref(),
                )
            })
        });
        for other in self.ledger.records.values_mut() {
            if other.change != ChangeState::SnapshotPending
                || other.scope.os_user != next.scope.os_user
            {
                continue;
            }
            let Some(snapshot) = other.snapshot.as_mut() else {
                continue;
            };
            let Some(input) = snapshot.input.as_mut() else {
                continue;
            };
            if input.seq == seq
                && other.scope == next.scope
                && other.conversation == next.conversation
            {
                continue;
            }
            if roots.iter().any(|a| {
                snapshot.roots.iter().any(|b| {
                    a.directory_identity == b.directory_identity
                        || ancestors
                            .as_ref()
                            .is_none_or(|ids| ids.contains(&b.directory_identity))
                        || input
                            .ancestors
                            .as_ref()
                            .is_none_or(|ids| ids.contains(&a.directory_identity))
                })
            }) {
                input.overlap = true;
                overlap = true;
                other.revision += 1;
                Self::rebill(other)?;
            }
        }
        next.participation_mut().unwrap().overlap = overlap;
        Ok(())
    }

    /// First-time joins are recorded before spawn. Duplicate generations
    /// must be answered from the dispatch receipt, never executed again.
    pub fn join_input(
        &mut self,
        scope: &Scope,
        id: &str,
        executor: &Executor,
        generation: &str,
        now: u64,
    ) -> io::Result<bool> {
        identity(generation)?;
        let record = self
            .ledger
            .records
            .get(id)
            .filter(|r| {
                &r.scope == scope
                    && r.change == ChangeState::SnapshotPending
                    && r.executor.as_deref() == Some(executor.id())
                    && r.expires_at_ms > now
                    && !r.discard_requested
            })
            .ok_or_else(|| invalid("input snapshot unavailable"))?;
        self.require_execution_epoch(record.storage_epoch)?;
        if self.is_deleted(scope, &record.conversation) {
            return Err(invalid("conversation deleted"));
        }
        let record = self.ledger.records.get_mut(id).unwrap();
        let participation = record
            .participation_mut()
            .ok_or_else(|| invalid("input snapshot required"))?;
        if participation.active.contains(generation) || participation.exited.contains(generation) {
            return Ok(false);
        }
        if participation.sealed {
            return Err(invalid("input already sealed"));
        }
        participation.active.insert(generation.to_owned());
        record.revision += 1;
        Self::rebill(record)?;
        self.persist()?;
        Ok(true)
    }

    /// Call only on a confirmed exit or a definite failure to start.
    pub fn leave_input(
        &mut self,
        scope: &Scope,
        id: &str,
        executor: &Executor,
        generation: &str,
        ran: bool,
    ) -> io::Result<bool> {
        let record = self
            .ledger
            .records
            .get_mut(id)
            .filter(|r| {
                &r.scope == scope
                    && r.change == ChangeState::SnapshotPending
                    && r.executor.as_deref() == Some(executor.id())
            })
            .ok_or_else(|| invalid("snapshot executor changed"))?;
        let input = record
            .participation_mut()
            .ok_or_else(|| invalid("input snapshot required"))?;
        if !input.active.remove(generation) {
            return Err(invalid("execution is not active"));
        }
        input.ran |= ran;
        input.exited.insert(generation.to_string());
        let ready = input.ready();
        record.revision += 1;
        Self::rebill(record)?;
        self.persist()?;
        Ok(ready)
    }

    /// Remember the boundary even if the prepare frame has not arrived yet.
    pub fn seal_input(
        &mut self,
        scope: &Scope,
        conversation: &str,
        seq: u64,
        epoch: u64,
    ) -> io::Result<Vec<String>> {
        self.require_execution_epoch(epoch)?;
        if self.is_deleted(scope, conversation) || seq == 0 {
            return Err(invalid("input unavailable"));
        }
        let marker = self
            .ledger
            .sealed_inputs
            .entry(scope.key(conversation))
            .or_default();
        *marker = (*marker).max(seq);
        let mut ready = Vec::new();
        for record in self.ledger.records.values_mut() {
            if record.scope != *scope
                || record.conversation != conversation
                || record.change != ChangeState::SnapshotPending
                || record.storage_epoch != epoch
            {
                continue;
            }
            if let Some(input) = record.participation_mut()
                && input.seq <= seq
            {
                input.sealed = true;
                if input.ready() {
                    ready.push(record.id.clone());
                }
                record.revision += 1;
                Self::rebill(record)?;
            }
        }
        self.persist()?;
        Ok(ready)
    }
}

impl LockedVault {
    /// Writers run under the same vault guard as their backup and publication.
    /// A restore never races another command still writing this directory.
    pub fn native_writer(
        &mut self,
        scope: &Scope,
        conversation: &str,
        seq: Option<u64>,
        directory: &str,
        ancestors: Option<&[String]>,
        restore: bool,
    ) -> io::Result<()> {
        if let Some(seq) = seq {
            self.require_open_input(scope, conversation, seq)?
        }
        let pruned = crate::clock_guard::current_boot_id()
            .map(|boot| self.prune_outside_writers_for_boot(&boot))
            .unwrap_or(false);
        if restore
            && self
                .ledger
                .outside_writers
                .values()
                .any(|writer| writer.intersects(&scope.os_user, directory, ancestors))
        {
            if pruned {
                let _ = self.persist();
            }
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "active command has no backup",
            ));
        }
        if pruned {
            self.persist()?;
        }
        self.native_input = seq.map(|seq| NativeInput {
            seq,
            covered: 0,
            ignored: false,
        });
        let mut changed = false;
        for record in self.ledger.records.values_mut() {
            if record.scope.os_user != scope.os_user
                || record.change != ChangeState::SnapshotPending
            {
                continue;
            }
            let Some(snapshot) = record.snapshot.as_mut() else {
                continue;
            };
            let Some(input) = snapshot.input.as_mut() else {
                continue;
            };
            if input
                .ancestors
                .as_ref()
                .is_some_and(|ids| !ids.iter().any(|id| id == directory))
                && ancestors.is_some_and(|ids| {
                    snapshot.roots.iter().all(|root| {
                        root.directory_identity != directory
                            && !ids.contains(&root.directory_identity)
                    })
                })
            {
                continue;
            }
            if restore && !input.active.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "directory still has an active writer",
                ));
            }
            if seq == Some(input.seq)
                && record.scope == *scope
                && record.conversation == conversation
            {
                continue;
            }
            if !input.overlap {
                input.overlap = true;
                record.revision += 1;
                Self::rebill(record)?;
                changed = true;
            }
        }
        if changed {
            self.persist()?
        }
        Ok(())
    }
}

/// Fixed-width coverage is updated together with publication of the final scan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct NativeInput {
    pub seq: u64,
    pub covered: u8,
    pub ignored: bool,
}

#[derive(Default)]
pub(crate) struct Observations {
    pub prior: std::collections::BTreeMap<String, Option<String>>,
    pub covered: Vec<String>,
}
impl LockedVault {
    /// A native text authority names a single leaf of the opened directory.
    /// Freeze its first inclusion decision without enumerating siblings.
    pub fn observe_text_target(
        &mut self,
        scope: &Scope,
        conversation: &str,
        directory: &str,
        handle: &std::fs::File,
        name: &str,
    ) {
        let Some(input) = self.native_input.as_mut() else {
            return;
        };
        let first = self.ledger.records.values().find(|r| {
            r.scope == *scope
                && r.conversation == conversation
                && r.native_input.as_ref().is_some_and(|n| n.seq == input.seq)
                && r.directory_identity == directory
                && r.inline_entry().is_some_and(|entry| entry.rel_path == name)
        });
        input.ignored = first.and_then(|r| r.native_input.as_ref()).map_or_else(
            || {
                let mut rules = snapshot::scan::Rules::default();
                rules.load(handle, "");
                !rules.includes(name)
            },
            |n| n.ignored,
        );
    }

    pub(crate) fn before_native(&self, id: &str, root: &str) -> io::Result<Observations> {
        let mut result = Observations::default();
        let snapshot = &self.ledger.records[id];
        let Some(input) = snapshot.participation() else {
            return Ok(result);
        };
        let mut records = self
            .ledger
            .records
            .values()
            .filter(|r| {
                r.native_input
                    .as_ref()
                    .is_some_and(|n| n.seq == input.seq && !n.ignored)
                    && r.scope == snapshot.scope
                    && r.conversation == snapshot.conversation
                    && r.storage_epoch == snapshot.storage_epoch
                    && r.directory_identity == root
                    && r.change == ChangeState::Succeeded
            })
            .collect::<Vec<_>>();
        records.sort_by_key(|r| r.sequence);
        for r in records {
            if r.sequence < snapshot.sequence {
                for entry in self.entry_table(r)? {
                    result
                        .prior
                        .entry(entry.rel_path)
                        .or_insert_with(|| entry.before.map(|obj| obj.sha256));
                }
            }
            result.covered.push(r.id.clone());
        }
        Ok(result)
    }
    pub(crate) fn mark_covered(&mut self, ids: &[String]) {
        for id in ids {
            if let Some(record) = self.ledger.records.get_mut(id)
                && let Some(input) = record.native_input.as_mut()
            {
                input.covered = 1;
            }
        }
    }
    /// Compare the first and last observed versions only. A complete directory
    /// scan already accounted for its native writes before the report was cut.
    pub fn native_delta(
        &self,
        scope: &Scope,
        conversation: &str,
        seq: u64,
        operations: &[String],
    ) -> io::Result<Option<WorkspaceDelta>> {
        let mut net = WorkspaceDelta::Unchanged;
        let mut versions = std::collections::BTreeMap::new();
        let mut records = Vec::new();
        for operation in operations {
            let Some(record) = self.operation_record(scope, conversation, operation)? else {
                net = WorkspaceDelta::Unknown;
                continue;
            };
            let Some(input) = record.native_input.as_ref().filter(|n| n.seq == seq) else {
                net = WorkspaceDelta::Unknown;
                continue;
            };
            if input.ignored || input.covered != 0 || record.change == ChangeState::Aborted {
                continue;
            }
            if record.change != ChangeState::Succeeded {
                net = WorkspaceDelta::Unknown;
                continue;
            }
            if self.ledger.records.values().any(|r| {
                r.scope == *scope
                    && r.conversation == conversation
                    && r.change == ChangeState::SnapshotPending
                    && r.participation().is_some_and(|input| input.seq == seq)
                    && r.snapshot.as_ref().is_some_and(|s| {
                        s.roots
                            .iter()
                            .any(|root| root.directory_identity == record.directory_identity)
                    })
            }) {
                return Ok(None);
            }
            records.push(record);
        }
        records.sort_by_key(|r| r.sequence);
        for record in records {
            for entry in self.entry_table(record)? {
                let after = entry.after.map(|v| v.sha256);
                versions
                    .entry(entry.lineage)
                    .or_insert_with(|| (entry.before.map(|v| v.sha256), None))
                    .1 = after;
            }
        }
        if versions.values().any(|(first, last)| first != last) {
            net = WorkspaceDelta::Changed
        }
        Ok(Some(net))
    }
}

/// Public metadata snapshot of a registered outside writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutsideWriterInfo {
    pub id: String,
    pub os_user: String,
    pub boot_id: Option<String>,
}

/// A skipped backup must not be interpreted as an absence of writers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct OutsideWriter {
    os_user: String,
    roots: Vec<(String, Option<Vec<String>>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot_id: Option<String>,
}
impl OutsideWriter {
    fn intersects(&self, user: &str, directory: &str, ancestors: Option<&[String]>) -> bool {
        self.os_user == user
            && (self.roots.is_empty()
                || self.roots.iter().any(|(identity, parents)| {
                    directory == identity
                        || ancestors.is_none_or(|a| a.contains(identity))
                        || parents
                            .as_ref()
                            .is_none_or(|ids| ids.iter().any(|id| id == directory))
                }))
    }
}
impl LockedVault {
    fn prune_outside_writers_for_boot(&mut self, current_boot: &str) -> bool {
        let before = self.ledger.outside_writers.len();
        self.ledger
            .outside_writers
            .retain(|_, writer| writer.boot_id.as_deref().is_none_or(|b| b == current_boot));
        self.ledger.outside_writers.len() < before
    }

    pub fn prune_outside_writers(
        &mut self,
        mut is_dead: impl FnMut(&OutsideWriterInfo) -> bool,
    ) -> io::Result<usize> {
        let before = self.ledger.outside_writers.len();
        self.ledger.outside_writers.retain(|id, writer| {
            !is_dead(&OutsideWriterInfo {
                id: id.clone(),
                os_user: writer.os_user.clone(),
                boot_id: writer.boot_id.clone(),
            })
        });
        let removed = before.saturating_sub(self.ledger.outside_writers.len());
        if removed > 0 {
            self.persist()?;
        }
        Ok(removed)
    }

    fn enter_unprotected_with_boot(
        &mut self,
        os_user: &str,
        roots: Vec<(String, Option<Vec<String>>)>,
        current_boot: Option<String>,
    ) -> io::Result<String> {
        if let Some(boot) = current_boot.as_deref() {
            self.prune_outside_writers_for_boot(boot);
        }
        let writer = OutsideWriter {
            os_user: os_user.to_owned(),
            roots,
            boot_id: current_boot,
        };
        for record in self
            .ledger
            .records
            .values_mut()
            .filter(|r| r.change == ChangeState::SnapshotPending)
        {
            let Some(snapshot) = &mut record.snapshot else {
                continue;
            };
            let Some(input) = &mut snapshot.input else {
                continue;
            };
            if !input.overlap
                && snapshot.roots.iter().any(|root| {
                    writer.intersects(
                        &record.scope.os_user,
                        &root.directory_identity,
                        input.ancestors.as_deref(),
                    )
                })
            {
                input.overlap = true;
                record.revision += 1;
                Self::rebill(record)?;
            }
        }
        let id = ledger::random_id();
        self.ledger.outside_writers.insert(id.clone(), writer);
        self.persist()?;
        Ok(id)
    }
    pub fn enter_unprotected(
        &mut self,
        os_user: &str,
        roots: Vec<(String, Option<Vec<String>>)>,
    ) -> io::Result<String> {
        self.enter_unprotected_with_boot(os_user, roots, crate::clock_guard::current_boot_id())
    }
    pub fn exit_unprotected(&mut self, id: &str) -> io::Result<()> {
        self.ledger.outside_writers.remove(id);
        self.persist()
    }
}

#[cfg(test)]
mod outside_writer_tests {
    use super::*;

    #[test]
    fn outside_writers_from_previous_boot_are_pruned_on_enter_and_prune() {
        let root = tempfile::tempdir().unwrap();
        let vault = Vault::open(root.path()).unwrap();
        let mut locked = vault.lock().unwrap();
        let old = locked
            .enter_unprotected_with_boot(
                "alice",
                vec![("dir".into(), Some(vec!["root".into()]))],
                Some("boot-1".into()),
            )
            .unwrap();
        assert!(locked.ledger.outside_writers.contains_key(&old));
        let next = locked
            .enter_unprotected_with_boot(
                "alice",
                vec![("other".into(), Some(vec!["root".into()]))],
                Some("boot-2".into()),
            )
            .unwrap();
        assert!(!locked.ledger.outside_writers.contains_key(&old));
        assert!(locked.ledger.outside_writers.contains_key(&next));
        let removed = locked
            .prune_outside_writers(|info| info.id == next)
            .unwrap();
        assert_eq!(removed, 1);
        assert!(locked.ledger.outside_writers.is_empty());
    }
}
