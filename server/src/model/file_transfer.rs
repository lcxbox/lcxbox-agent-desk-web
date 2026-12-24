use desk_utils::error::DeskErrorCode;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// File transfer message types (JSON text messages over DataChannel)
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FileTransferMessage {
    /// Browser → Server: Request to download a file
    DownloadRequest(DownloadRequest),
    /// Server → Browser: Response with file metadata
    DownloadResponse(DownloadResponse),
    /// Browser → Server: Request to upload a file
    UploadRequest(UploadRequest),
    /// Server → Browser: Response confirming upload
    UploadResponse(UploadResponse),
    UploadStateChanged(UploadStateChanged),
    /// Either direction: Transfer completed
    TransferComplete(TransferComplete),
    /// Either direction: Transfer error
    TransferError(TransferError),
    /// Either direction: Cancel an active transfer
    TransferCancel(TransferCancel),
    OpenFileRead(DownloadRequest),
    FileReadOpened(FileReadOpened),
    FileReadStateChanged(TransferCancel),
    ReadFileRange(ReadFileRange),
    CloseFileRead(TransferCancel),
    FileReadClosed(TransferCancel),
    CloseFileTransfers,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DownloadRequest {
    pub transfer_id: String,
    pub file_path: String,
    /// Bounded preview only. Omit for an ordinary download.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_limit: Option<u64>,
    /// Version of the exact preview bytes retained by this controller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub if_preview_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DownloadResponse {
    pub transfer_id: String,
    pub file_name: String,
    pub file_size: u64,
    pub chunk_size: usize,
    pub total_chunks: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FileReadOpened {
    pub transfer_id: String,
    pub file_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReadFileRange {
    pub transfer_id: String,
    pub read_id: String,
    pub offset: u64,
    pub length: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UploadRequest {
    pub transfer_id: String,
    pub target_dir: Option<String>,
    pub target_location: Option<UploadLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    pub file_name: String,
    pub file_size: u64,
    pub chunk_size: usize,
    pub total_chunks: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UploadResponse {
    pub transfer_id: String,
    pub accepted: bool,
    pub message: Option<String>,
    pub resolved_target_dir: String,
    pub resolved_file_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UploadLocation {
    Downloads,
    AgentSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UploadPhase {
    AwaitingApproval,
    Preparing,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UploadStateChanged {
    pub transfer_id: String,
    pub phase: UploadPhase,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TransferComplete {
    pub transfer_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_target_dir: Option<String>,
    /// SHA-256 of the preview content in lowercase hexadecimal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_sha256: Option<String>,
    /// A matching conditional preview completes without metadata or chunks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_unchanged: Option<bool>,
}

/// Terminal failure of one transfer.
///
/// Every path that abandons a transfer must send this — a host that merely
/// drops the command leaves the browser waiting on a transfer that will never
/// produce another byte.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TransferError {
    pub transfer_id: String,
    /// Machine-readable cause. Required, and deliberately not an `Option`: the
    /// browser localizes from this code, and a default would have to be
    /// `SUCCESS` (0), which reads as "no error".
    pub error_code: DeskErrorCode,
    /// Human-readable detail, used when the code alone does not identify the
    /// problem (a path, an OS error, a size mismatch). Not localized.
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TransferCancel {
    pub transfer_id: String,
}

/// Binary data chunk header:
/// - transfer_id: 36 bytes (UUID string as UTF-8)
/// - chunk_index: 4 bytes (u32 big-endian)
/// - remaining: file data
pub const BINARY_HEADER_SIZE: usize = 36 + 4;

/// Parse a binary chunk header from raw bytes.
/// Returns (transfer_id, chunk_index, data_slice).
pub fn parse_binary_chunk(data: &[u8]) -> Option<(&str, u32, &[u8])> {
    if data.len() < BINARY_HEADER_SIZE {
        return None;
    }
    let transfer_id = std::str::from_utf8(&data[..36]).ok()?;
    let chunk_index = u32::from_be_bytes([data[36], data[37], data[38], data[39]]);
    Some((transfer_id, chunk_index, &data[BINARY_HEADER_SIZE..]))
}

/// Build a binary chunk with header prepended.
pub fn build_binary_chunk(transfer_id: &str, chunk_index: u32, data: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(BINARY_HEADER_SIZE + data.len());
    // transfer_id must be exactly 36 bytes (UUID format)
    let id_bytes = transfer_id.as_bytes();
    debug_assert_eq!(id_bytes.len(), 36);
    buf.extend_from_slice(id_bytes);
    buf.extend_from_slice(&chunk_index.to_be_bytes());
    buf.extend_from_slice(data);
    buf
}
