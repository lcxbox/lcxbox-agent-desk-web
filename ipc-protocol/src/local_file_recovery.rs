//! Local OS-user recovery is deliberately separate from remote scoped commands.
//! Only a host-authenticated local user may access backups across authorities.
use desk_agent_protocol::file_recovery::{
    FileRecoveryCleanupDto, FileRecoveryCommand, FileRecoveryEntryDiffDto,
    FileRecoveryEntryPageDto, FileRecoveryFailure, FileRecoveryPageDto, MAX_EXPORT_PACKAGE_BYTES,
};
use serde::{Deserialize, Serialize};
use wincode::{SchemaRead, SchemaWrite};

#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite)]
pub struct LocalFileRecoveryRequest {
    pub request_id: String,
    pub os_user: String,
    pub session_id: u32,
    pub deadline_unix_ms: u64,
    pub command: LocalFileRecoveryCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize, SchemaRead, SchemaWrite)]
pub struct LocalFileRecoveryReply {
    pub request_id: String,
    pub outcome: Result<LocalFileRecoveryOutcome, FileRecoveryFailure>,
}

impl std::fmt::Debug for LocalFileRecoveryCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalFileRecoveryCommand(<private>)")
    }
}
impl std::fmt::Debug for LocalFileRecoveryOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalFileRecoveryOutcome(<private>)")
    }
}

#[derive(Clone, Serialize, Deserialize, SchemaRead, SchemaWrite)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocalFileRecoveryCommand {
    Query {
        after: Option<String>,
    },
    RetryCleanup,
    Discard {
        recovery_id: String,
        conversation_id: String,
        confirmed: bool,
    },
    ConfirmClock {
        displayed_time_unix_ms: u64,
        confirmed: bool,
    },
    /// One chunk of the package of one record entry, from `offset`.
    Export {
        recovery_id: String,
        entry: u32,
        offset: u64,
    },
    /// One page of a record's entries, from entry index `offset`.
    QueryEntries {
        recovery_id: String,
        offset: u32,
    },
    /// The line diff of one record entry.
    DiffEntry {
        recovery_id: String,
        entry: u32,
    },
}

impl LocalFileRecoveryCommand {
    pub fn validate(&self) -> Result<(), &'static str> {
        // A cursor uses the same record ID format without requiring a
        // conversation that local historical material does not have.
        let record_id = |recovery_id: &String| FileRecoveryCommand::Query {
            conversation_id: None,
            after: Some(recovery_id.clone()),
        };
        // Reuse the existing ID, cursor and explicit-confirmation contract.
        // Export, entry pages and diffs are local operations without a
        // conversation scope.
        let equivalent = match self {
            Self::Query { after } => FileRecoveryCommand::Query {
                conversation_id: None,
                after: after.clone(),
            },
            Self::RetryCleanup => FileRecoveryCommand::RetryCleanup,
            Self::Discard {
                recovery_id,
                conversation_id,
                confirmed,
            } => FileRecoveryCommand::Discard {
                recovery_id: recovery_id.clone(),
                conversation_id: conversation_id.clone(),
                confirmed: *confirmed,
            },
            Self::ConfirmClock {
                displayed_time_unix_ms,
                confirmed,
            } => FileRecoveryCommand::ConfirmClock {
                displayed_time_unix_ms: *displayed_time_unix_ms,
                confirmed: *confirmed,
            },
            Self::Export {
                recovery_id,
                offset,
                ..
            } => {
                if *offset >= MAX_EXPORT_PACKAGE_BYTES {
                    return Err("Invalid file recovery command fields");
                }
                record_id(recovery_id)
            }
            Self::QueryEntries { recovery_id, .. } | Self::DiffEntry { recovery_id, .. } => {
                record_id(recovery_id)
            }
        };
        equivalent.validate()
    }
}

#[derive(Clone, Serialize, Deserialize, SchemaRead, SchemaWrite)]
#[allow(
    clippy::large_enum_variant,
    reason = "IPC reply moved once per request; boxing the page would touch every platform's handlers"
)]
pub enum LocalFileRecoveryOutcome {
    Page(FileRecoveryPageDto),
    Cleanup(FileRecoveryCleanupDto),
    ExportChunk(LocalExportChunk),
    Entries(FileRecoveryEntryPageDto),
    EntryDiff(FileRecoveryEntryDiffDto),
}

/// One chunk of a local export package. Every chunk of one download carries
/// the same revision and total size.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite)]
pub struct LocalExportChunk {
    pub package_revision: u64,
    pub total_size: u64,
    pub offset: u64,
    pub data: Vec<u8>,
}

impl LocalFileRecoveryOutcome {
    pub fn into_page(self) -> Result<FileRecoveryPageDto, &'static str> {
        match self {
            Self::Page(page) => Ok(page),
            _ => Err("Unexpected local recovery response"),
        }
    }
    pub fn into_cleanup(self) -> Result<FileRecoveryCleanupDto, &'static str> {
        match self {
            Self::Cleanup(report) => Ok(report),
            _ => Err("Unexpected local recovery response"),
        }
    }
    pub fn into_export_chunk(self) -> Result<LocalExportChunk, &'static str> {
        match self {
            Self::ExportChunk(chunk) => Ok(chunk),
            _ => Err("Unexpected local recovery response"),
        }
    }
    pub fn into_entries(self) -> Result<FileRecoveryEntryPageDto, &'static str> {
        match self {
            Self::Entries(page) => Ok(page),
            _ => Err("Unexpected local recovery response"),
        }
    }
    pub fn into_entry_diff(self) -> Result<FileRecoveryEntryDiffDto, &'static str> {
        match self {
            Self::EntryDiff(diff) => Ok(diff),
            _ => Err("Unexpected local recovery response"),
        }
    }
}
