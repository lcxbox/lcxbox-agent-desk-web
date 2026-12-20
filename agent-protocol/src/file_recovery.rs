//! Owner-only backup management, separate from the model capability/tool catalog.
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotPhase {
    Prepare,
    Seal,
    Query,
}

/// Wire payloads reserved for the central-to-device snapshot controls.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotProbe {
    pub authority: String,
    pub os_user: String,
    pub conversation_id: String,
    pub seq: u64,
    pub epoch: u64,
    pub operation_id: String,
    pub native_operations: Vec<String>,
    pub phase: SnapshotPhase,
}
impl From<SnapshotProbe> for FileRecoveryRequest {
    fn from(p: SnapshotProbe) -> Self {
        Self {
            expected_authority: Some(p.authority),
            expected_os_user: Some(p.os_user),
            command: FileRecoveryCommand::InputSnapshot {
                conversation_id: p.conversation_id,
                seq: p.seq,
                epoch: p.epoch,
                operation_id: p.operation_id,
                native_operations: p.native_operations,
                phase: p.phase,
            },
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotReport {
    pub authority: String,
    pub os_user: String,
    pub operation_id: String,
    pub status: Box<crate::exec::InputSnapshotStatus>,
}
impl From<SnapshotReport> for FileRecoveryReply {
    fn from(r: SnapshotReport) -> Self {
        Self {
            authority: r.authority,
            os_user: r.os_user,
            outcome: FileRecoveryOutcome::InputSnapshot {
                operation_id: r.operation_id,
                status: r.status,
            },
        }
    }
}

pub const MANAGEMENT_GRANT: &str = "file.recovery.manage";
/// Most raw bytes of one export chunk; its base64 form stays well inside one
/// signaling frame.
pub const MAX_EXPORT_CHUNK_BYTES: usize = 512 * 1024;
/// Largest export package a host streams.
pub const MAX_EXPORT_PACKAGE_BYTES: u64 = 17 * 1024 * 1024;
/// Entries one entry page lists.
pub const MAX_ENTRY_PAGE: usize = 100;
/// Encoded bytes of one entry page; a page ends before the entry that would
/// exceed it and always holds at least one entry.
pub const MAX_ENTRY_PAGE_BYTES: usize = 512 * 1024;
/// Encoded bytes of one entry diff; a larger diff is reported as too large.
pub const MAX_ENTRY_DIFF_BYTES: usize = 128 * 1024;
/// Lines of one entry diff: at most 2048 changed lines per side and two
/// context lines before and after the changed region.
pub const MAX_ENTRY_DIFF_LINES: usize = 2 * 2048 + 4;

#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum FileRecoveryCommand {
    /// Internal host request, rejected by both HTTP controllers.
    #[serde(skip)]
    InputSnapshot {
        conversation_id: String,
        seq: u64,
        epoch: u64,
        operation_id: String,
        native_operations: Vec<String>,
        phase: SnapshotPhase,
    },
    Query {
        conversation_id: Option<String>,
        after: Option<String>,
    },
    SetPolicy {
        retention_days: u32,
        max_bytes: u64,
    },
    DeleteConversation {
        conversation_id: String,
    },
    RetryCleanup,
    ConfirmClock {
        displayed_time_unix_ms: u64,
        confirmed: bool,
    },
    Discard {
        recovery_id: String,
        conversation_id: String,
        confirmed: bool,
    },
    /// One chunk of the package of one record entry, from `offset`.
    Export {
        recovery_id: String,
        conversation_id: String,
        entry: u32,
        offset: u64,
    },
    /// One page of a record's entries, from entry index `offset`.
    QueryEntries {
        recovery_id: String,
        conversation_id: String,
        offset: u32,
    },
    /// The line diff of one record entry.
    DiffEntry {
        recovery_id: String,
        conversation_id: String,
        entry: u32,
    },
}
impl FileRecoveryCommand {
    pub fn snapshot_phase(&self) -> Option<SnapshotPhase> {
        match self {
            Self::InputSnapshot { phase, .. } => Some(*phase),
            _ => None,
        }
    }
    /// The conversation whose material the command reads or changes.
    pub fn conversation_id(&self) -> Option<&str> {
        match self {
            Self::Query {
                conversation_id, ..
            } => conversation_id.as_deref(),
            Self::InputSnapshot {
                conversation_id, ..
            }
            | Self::DeleteConversation { conversation_id }
            | Self::Discard {
                conversation_id, ..
            }
            | Self::Export {
                conversation_id, ..
            }
            | Self::QueryEntries {
                conversation_id, ..
            }
            | Self::DiffEntry {
                conversation_id, ..
            } => Some(conversation_id),
            Self::SetPolicy { .. } | Self::RetryCleanup | Self::ConfirmClock { .. } => None,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        fn identity(value: &str) -> bool {
            !value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
        }
        fn record_id(value: &str) -> bool {
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
        let valid = match self {
            Self::InputSnapshot {
                conversation_id,
                seq,
                operation_id,
                native_operations,
                ..
            } => {
                identity(conversation_id)
                    && *seq > 0
                    && identity(operation_id)
                    && native_operations.len() <= 1024
                    && native_operations.iter().all(|op| identity(op))
            }
            Self::Query {
                conversation_id,
                after,
            } => {
                conversation_id.as_deref().is_none_or(identity)
                    && after.as_deref().is_none_or(record_id)
            }
            Self::SetPolicy {
                retention_days,
                max_bytes,
            } => {
                (1..=3650).contains(retention_days)
                    && (1_048_576..=10_737_418_240).contains(max_bytes)
            }
            Self::DeleteConversation { conversation_id } => identity(conversation_id),
            Self::RetryCleanup => true,
            Self::ConfirmClock {
                displayed_time_unix_ms,
                confirmed,
            } => *confirmed && *displayed_time_unix_ms > 0,
            Self::Discard {
                recovery_id,
                conversation_id,
                confirmed,
            } => *confirmed && record_id(recovery_id) && identity(conversation_id),
            Self::Export {
                recovery_id,
                conversation_id,
                offset,
                ..
            } => {
                record_id(recovery_id)
                    && identity(conversation_id)
                    && *offset < MAX_EXPORT_PACKAGE_BYTES
            }
            Self::QueryEntries {
                recovery_id,
                conversation_id,
                ..
            }
            | Self::DiffEntry {
                recovery_id,
                conversation_id,
                ..
            } => record_id(recovery_id) && identity(conversation_id),
        };
        if valid {
            Ok(())
        } else {
            Err("Invalid file recovery command fields")
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryRequest {
    /// Returned by the device; set on follow-ups to reject a changed connection domain.
    pub expected_authority: Option<String>,
    /// Returned by the worker; follow-ups must stay in the same OS user's vault.
    pub expected_os_user: Option<String>,
    pub command: FileRecoveryCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryPolicyDto {
    pub retention_days: u32,
    pub max_bytes: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
pub struct FileRecoveryRecordDto {
    pub recovery_id: String,
    pub conversation_id: String,
    /// `text_create`, `text_edit`, `text_delete`, `text_restore`, `command_snapshot` or
    /// `command_restore`.
    pub kind: String,
    /// The command of a command snapshot, at most 1 KiB including an
    /// ellipsis; managed secrets appear as their `<secret:REF>` placeholders.
    pub command: Option<String>,
    /// Set by the host for remote listings only.
    pub conversation_title: Option<String>,
    pub file_name: String,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    /// Bytes of objects this record newly stored; objects can be shared with
    /// other records, so discarding it may free less.
    pub size_bytes: u64,
    /// Files this record covers; each exports separately.
    pub entry_count: u32,
    pub change_state: String,
    pub material_state: String,
    pub cleanup_pending: bool,
    pub cleanup_reason: Option<String>,
    pub export_available: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
pub struct FileRecoveryPageDto {
    pub execution_epoch: u64,
    pub policy: FileRecoveryPolicyDto,
    pub used_bytes: u64,
    /// Included in used_bytes; not additional capacity consumption.
    pub reserved_bytes: u64,
    pub records: Vec<FileRecoveryRecordDto>,
    pub next_cursor: Option<String>,
    pub cleanup_warning: Option<FileRecoveryFailure>,
    pub clock_confirmation_time_unix_ms: Option<u64>,
    pub oldest_pending_at_unix_ms: Option<u64>,
    pub oldest_pending_record: Option<FileRecoveryRecordDto>,
}
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FileRecoveryChangeKind {
    Added,
    Modified,
    Deleted,
}
/// One file of a record.
#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
pub struct FileRecoveryEntryDto {
    /// Index of the entry in the whole record, for diff and export requests.
    pub entry: u32,
    /// Snapshot root `path` is relative to; 0 for text records.
    pub root: u32,
    /// Path relative to the root, or the file name of a text record.
    pub path: String,
    /// The change that happened; only for completed text operations and
    /// command snapshots.
    pub change: Option<FileRecoveryChangeKind>,
    /// Both sides of a command snapshot change are saved text; always true
    /// for text records.
    pub protected: bool,
    /// Size after the change (before it for a deletion); completed command
    /// snapshots only.
    pub size_bytes: Option<u64>,
    pub diff_available: bool,
    /// The previous version is saved and can be exported.
    pub export_available: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
pub struct FileRecoveryEntryPageDto {
    pub entries: Vec<FileRecoveryEntryDto>,
    pub next_offset: Option<u32>,
    /// Device paths of the snapshot roots by root index; only roots used by
    /// this page's entries are set.
    pub root_paths: Vec<Option<String>>,
    /// The record's `change_state`, as in `FileRecoveryRecordDto`.
    pub record_state: String,
}
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FileRecoveryDiffOp {
    Context,
    Add,
    Remove,
}
/// The terminator a line had in the file.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FileRecoveryLineEnding {
    Lf,
    Crlf,
    None,
}
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
pub struct FileRecoveryDiffLine {
    pub op: FileRecoveryDiffOp,
    /// The line without its terminator.
    pub text: String,
    pub ending: FileRecoveryLineEnding,
}
/// Line numbers are 1-based; a side that does not exist starts at 0.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
pub struct FileRecoveryDiffHunk {
    pub old_start: u32,
    pub new_start: u32,
    pub lines: Vec<FileRecoveryDiffLine>,
}
/// A complete diff, or none when it exceeds the comparison or size bounds.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileRecoveryDiffResult {
    Hunks { hunks: Vec<FileRecoveryDiffHunk> },
    TooLarge,
}
#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
pub struct FileRecoveryEntryDiffDto {
    pub entry: u32,
    pub root: u32,
    pub path: String,
    pub change: FileRecoveryChangeKind,
    pub result: FileRecoveryDiffResult,
}
#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
pub struct FileRecoveryCleanupDto {
    pub pending_files: u64,
    pub unknown_outcomes: u64,
}

// Wire enum: variants stay inline so serde, wincode and OpenAPI shapes are unchanged.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileRecoveryOutcome {
    #[serde(skip)]
    InputSnapshot {
        operation_id: String,
        status: Box<crate::exec::InputSnapshotStatus>,
    },
    Page {
        page: FileRecoveryPageDto,
    },
    Policy {
        policy: FileRecoveryPolicyDto,
    },
    Cleanup {
        report: FileRecoveryCleanupDto,
    },
    Deleted {
        complete: bool,
    },
    /// One package chunk. Every chunk of one download carries the same
    /// revision and total size; a change between chunks ends the download.
    ExportChunk {
        package_revision: u64,
        total_size: u64,
        offset: u64,
        data_base64: String,
    },
    Entries {
        page: FileRecoveryEntryPageDto,
    },
    EntryDiff {
        diff: FileRecoveryEntryDiffDto,
    },
    Unavailable {
        reason: FileRecoveryFailure,
    },
}
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FileRecoveryFailure {
    Unauthorized,
    InvalidRequest,
    IdentityChanged,
    Busy,
    StorageUnavailable,
    WorkerUnavailable,
    Unsupported,
    MaterialUnavailable,
    MaterialExpired,
    MaterialCleaning,
    MaterialCleaned,
    ClockChanged,
}
#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema)]
pub struct FileRecoveryReply {
    pub authority: String,
    pub os_user: String,
    pub outcome: FileRecoveryOutcome,
}

impl std::fmt::Debug for FileRecoveryOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InputSnapshot { .. } => "InputSnapshot(<private>)",
            Self::Page { .. } => "FileRecoveryPage(<private>)",
            Self::Policy { .. } => "FileRecoveryPolicy",
            Self::Cleanup { .. } => "FileRecoveryCleanup",
            Self::Deleted { .. } => "FileRecoveryDeleted",
            Self::ExportChunk { .. } => "FileRecoveryExportChunk(<private>)",
            Self::Entries { .. } => "FileRecoveryEntries(<private>)",
            Self::EntryDiff { .. } => "FileRecoveryEntryDiff(<private>)",
            Self::Unavailable { .. } => "FileRecoveryUnavailable",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn management_parameters_do_not_accept_actor_or_unbounded_selectors() {
        assert!(
            FileRecoveryCommand::ConfirmClock {
                displayed_time_unix_ms: 1000,
                confirmed: false
            }
            .validate()
            .is_err()
        );
        assert!(
            FileRecoveryCommand::ConfirmClock {
                displayed_time_unix_ms: 0,
                confirmed: true
            }
            .validate()
            .is_err()
        );
        assert!(
            FileRecoveryCommand::ConfirmClock {
                displayed_time_unix_ms: 1000,
                confirmed: true
            }
            .validate()
            .is_ok()
        );
        assert!(
            FileRecoveryCommand::Discard {
                recovery_id: "a".repeat(64),
                conversation_id: "conversation".into(),
                confirmed: false
            }
            .validate()
            .is_err()
        );
        assert!(
            FileRecoveryCommand::Discard {
                recovery_id: "a".repeat(64),
                conversation_id: "conversation".into(),
                confirmed: true
            }
            .validate()
            .is_ok()
        );
        assert!(serde_json::from_value::<FileRecoveryRequest>(serde_json::json!({
            "expected_authority": null, "actor_id": "another-owner", "command": {"operation": "retry_cleanup"}
        })).is_err());
        assert!(
            FileRecoveryCommand::Query {
                conversation_id: None,
                after: Some("../index".into())
            }
            .validate()
            .is_err()
        );
        assert!(
            FileRecoveryCommand::SetPolicy {
                retention_days: 0,
                max_bytes: 100_000_000
            }
            .validate()
            .is_err()
        );
        assert!(
            FileRecoveryCommand::Export {
                recovery_id: "a".repeat(64),
                conversation_id: String::new(),
                entry: 0,
                offset: 0,
            }
            .validate()
            .is_err()
        );
        assert!(
            FileRecoveryCommand::Export {
                recovery_id: "a".repeat(64),
                conversation_id: "conversation".into(),
                entry: 0,
                offset: 0,
            }
            .validate()
            .is_ok()
        );
        assert!(
            FileRecoveryCommand::Export {
                recovery_id: "a".repeat(64),
                conversation_id: "conversation".into(),
                entry: 0,
                offset: MAX_EXPORT_PACKAGE_BYTES,
            }
            .validate()
            .is_err()
        );
    }
    /// The value decoded from its JSON and from its wincode encoding.
    macro_rules! round_trip {
        ($value:expr, $ty:ty) => {{
            let json: $ty = serde_json::from_str(&serde_json::to_string($value).unwrap()).unwrap();
            let binary: $ty = wincode::deserialize(&wincode::serialize($value).unwrap()).unwrap();
            [json, binary]
        }};
    }
    fn diff() -> FileRecoveryEntryDiffDto {
        FileRecoveryEntryDiffDto {
            entry: 3,
            root: 1,
            path: "src/main.rs".into(),
            change: FileRecoveryChangeKind::Modified,
            result: FileRecoveryDiffResult::Hunks {
                hunks: vec![FileRecoveryDiffHunk {
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        FileRecoveryDiffLine {
                            op: FileRecoveryDiffOp::Remove,
                            text: "a".into(),
                            ending: FileRecoveryLineEnding::Lf,
                        },
                        FileRecoveryDiffLine {
                            op: FileRecoveryDiffOp::Add,
                            text: "b".into(),
                            ending: FileRecoveryLineEnding::None,
                        },
                    ],
                }],
            },
        }
    }
    #[test]
    fn diff_requests_are_validated_and_every_command_names_its_conversation() {
        let id = "a".repeat(64);
        let diff_entry =
            |recovery_id: &str, conversation_id: &str| FileRecoveryCommand::DiffEntry {
                recovery_id: recovery_id.into(),
                conversation_id: conversation_id.into(),
                entry: 7,
            };
        assert!(diff_entry(&id, "c").validate().is_ok());
        assert!(diff_entry("../index", "c").validate().is_err());
        assert!(diff_entry(&id, "").validate().is_err());
        assert!(diff_entry(&id, "a\nb").validate().is_err());
        let commands = [
            (
                FileRecoveryCommand::Query {
                    conversation_id: Some("q".into()),
                    after: None,
                },
                Some("q"),
            ),
            (
                FileRecoveryCommand::Query {
                    conversation_id: None,
                    after: None,
                },
                None,
            ),
            (
                FileRecoveryCommand::SetPolicy {
                    retention_days: 7,
                    max_bytes: 1 << 20,
                },
                None,
            ),
            (
                FileRecoveryCommand::DeleteConversation {
                    conversation_id: "d".into(),
                },
                Some("d"),
            ),
            (FileRecoveryCommand::RetryCleanup, None),
            (
                FileRecoveryCommand::ConfirmClock {
                    displayed_time_unix_ms: 1,
                    confirmed: true,
                },
                None,
            ),
            (
                FileRecoveryCommand::Discard {
                    recovery_id: id.clone(),
                    conversation_id: "x".into(),
                    confirmed: true,
                },
                Some("x"),
            ),
            (
                FileRecoveryCommand::Export {
                    recovery_id: id.clone(),
                    conversation_id: "e".into(),
                    entry: 0,
                    offset: 0,
                },
                Some("e"),
            ),
            (
                FileRecoveryCommand::QueryEntries {
                    recovery_id: id.clone(),
                    conversation_id: "p".into(),
                    offset: 0,
                },
                Some("p"),
            ),
            (diff_entry(&id, "f"), Some("f")),
        ];
        for (command, conversation) in &commands {
            assert_eq!(command.conversation_id(), *conversation, "{command:?}");
        }
    }
    #[test]
    fn entry_and_diff_replies_round_trip_through_json_and_wincode() {
        let page = FileRecoveryEntryPageDto {
            entries: vec![FileRecoveryEntryDto {
                entry: 1,
                root: 1,
                path: "a.txt".into(),
                change: Some(FileRecoveryChangeKind::Added),
                protected: true,
                size_bytes: Some(12),
                diff_available: true,
                export_available: false,
            }],
            next_offset: Some(2),
            root_paths: vec![None, Some("/home/u/project".into())],
            record_state: "succeeded".into(),
        };
        for decoded in round_trip!(&page, FileRecoveryEntryPageDto) {
            assert_eq!(decoded.root_paths, page.root_paths);
            assert_eq!(
                decoded.entries[0].change,
                Some(FileRecoveryChangeKind::Added)
            );
            assert_eq!(decoded.entries[0].size_bytes, Some(12));
            assert!(decoded.entries[0].diff_available);
        }
        let diff = diff();
        for decoded in round_trip!(&diff, FileRecoveryEntryDiffDto) {
            assert_eq!(decoded.result, diff.result);
            assert_eq!((decoded.entry, decoded.root), (3, 1));
        }
        let too_large = FileRecoveryEntryDiffDto {
            result: FileRecoveryDiffResult::TooLarge,
            ..diff
        };
        assert_eq!(
            serde_json::to_value(&too_large).unwrap()["result"],
            serde_json::json!({"kind": "too_large"})
        );
        for decoded in round_trip!(&too_large, FileRecoveryEntryDiffDto) {
            assert_eq!(decoded.result, FileRecoveryDiffResult::TooLarge);
        }
    }
    #[test]
    fn diff_hunks_use_the_encoding_the_device_budgets() {
        // The device measures `desk_utils::line_diff` hunks; their encoding
        // must equal this protocol's, byte for byte.
        let FileRecoveryDiffResult::Hunks { hunks } = diff().result else {
            unreachable!()
        };
        assert_eq!(
            serde_json::to_string(&hunks[0]).unwrap(),
            r#"{"old_start":1,"new_start":1,"lines":[{"op":"remove","text":"a","ending":"lf"},{"op":"add","text":"b","ending":"none"}]}"#
        );
    }
    #[test]
    fn debug_output_never_includes_backup_content() {
        let outcome = FileRecoveryOutcome::ExportChunk {
            package_revision: 1,
            total_size: 20,
            offset: 0,
            data_base64: "private-backup-bytes".into(),
        };
        assert!(!format!("{outcome:?}").contains("private-backup-bytes"));
        let outcome = FileRecoveryOutcome::EntryDiff { diff: diff() };
        assert!(!format!("{outcome:?}").contains("src/main.rs"));
    }
}
