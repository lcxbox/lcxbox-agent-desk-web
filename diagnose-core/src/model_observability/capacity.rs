//! Resource accounting policy, separate from quality and financial metrics.

use super::{InputConclusion, ObservationPayload, OperationOutcome, OutputOutcome, RequestOutcome};

pub const CLEANUP_BATCH_ROWS: u64 = 1_000;

#[derive(Debug, Clone, Copy)]
pub enum StorageKind {
    Event,
    Compact,
    Detail,
    Rollup,
}

pub fn low_water(limit: i64) -> i64 {
    limit.saturating_mul(4) / 5
}

/// Successful details are disposable first; pending and failed facts live longer.
pub fn retention_priority(payload: &ObservationPayload) -> i32 {
    match payload {
        ObservationPayload::Call(call) => match call.outcome {
            RequestOutcome::Returned if call.output == OutputOutcome::Accepted => 0,
            RequestOutcome::Pending => 1,
            _ => 2,
        },
        ObservationPayload::Attempt(attempt) => match attempt.outcome {
            RequestOutcome::Returned => 0,
            RequestOutcome::Pending => 1,
            _ => 2,
        },
        ObservationPayload::Tool(tool) => match tool.conclusion {
            InputConclusion::Accepted => 0,
            InputConclusion::Unknown => 1,
            InputConclusion::Rejected => 2,
        },
        ObservationPayload::Operation(operation) => match operation.outcome {
            OperationOutcome::Verified | OperationOutcome::Accepted => 0,
            OperationOutcome::Pending => 1,
            _ => 2,
        },
        ObservationPayload::Runtime(_) | ObservationPayload::Approval(_) => 1,
    }
}
