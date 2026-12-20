//! Storage-independent projection rules for live and retained observations.
use desk_diagnose_core::model_observability::{
    capacity::{CLEANUP_BATCH_ROWS, low_water},
    correction::{CorrectionFence, CorrectionResponse},
    protocol_correction::ProtocolCorrectionReason,
    *,
};
use serde::{Deserialize, Serialize};

pub fn cleanup_active(previous: bool, used: i64, limit: i64) -> bool {
    used >= limit.saturating_mul(9) / 10 || (previous && used > low_water(limit))
}

pub fn cleanup_batch(rows: i64, limit: u32, storage: bool) -> u64 {
    if storage {
        CLEANUP_BATCH_ROWS
    } else {
        u64::try_from(rows.saturating_sub(low_water(i64::from(limit))).max(1))
            .unwrap_or(CLEANUP_BATCH_ROWS)
            .min(CLEANUP_BATCH_ROWS)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorrectionState {
    pub fence: CorrectionFence,
    pub updated_at_ms: i64,
    pub projected_call_id: Option<String>,
    pub projected_fence: Option<CorrectionFence>,
    pub response: Option<CorrectionResponse>,
}

pub fn correction_eligible(tool: &ToolSnapshot) -> bool {
    tool.conclusion == InputConclusion::Rejected
        && tool.tool_key != "unknown"
        && tool
            .stages
            .get(&Stage::Dispatch)
            .is_none_or(|stage| *stage == StageOutcome::NotReached)
}

pub fn protocol_correction_eligible(
    call: &CallSnapshot,
    reason: ProtocolCorrectionReason,
) -> Option<bool> {
    if matches!(
        call.outcome,
        RequestOutcome::Pending | RequestOutcome::ObservationIncomplete
    ) {
        return None;
    }
    if reason == ProtocolCorrectionReason::ToolChoiceFallback {
        return Some(call.outcome != RequestOutcome::Returned);
    }
    if call.outcome != RequestOutcome::Returned {
        return Some(false);
    }
    if call.output == OutputOutcome::NotEvaluated {
        return None;
    }
    Some(match reason {
        ProtocolCorrectionReason::EmptyResponse => call.output == OutputOutcome::EmptyResponse,
        ProtocolCorrectionReason::TruncatedOutput => call.output == OutputOutcome::OutputTruncated,
        ProtocolCorrectionReason::CompletionInterpretation
        | ProtocolCorrectionReason::InvalidToolArguments => {
            call.output == OutputOutcome::InvalidStructuredOutput
        }
        ProtocolCorrectionReason::GoalControlMissing => call.output == OutputOutcome::Accepted,
        ProtocolCorrectionReason::ToolChoiceFallback => unreachable!(),
    })
}

impl CorrectionState {
    pub fn links(
        &self,
        parent: &ObservationEvent,
        parent_tool: &ToolSnapshot,
        child: &ObservationEvent,
        child_tool: &ToolSnapshot,
    ) -> bool {
        let Some(fence) = &self.projected_fence else {
            return false;
        };
        parent_tool.correction_status == CorrectionStatus::Linked
            && matches!(&self.response,Some(CorrectionResponse::Returned(Some(candidate)))
            if candidate.object_id==child.object_id && candidate.tool_key==child_tool.tool_key)
            && child_tool.correction_of.as_deref() == Some(parent.object_id.as_str())
            && child_tool.tool_key == parent_tool.tool_key
            && child_tool.ordinal == 0
            && self.projected_call_id.as_deref() == child.call_id.as_deref()
            && self.fence.same_input(fence)
            && self.fence.same_model(fence)
            && fence.matches_attribution(&child.attribution)
    }
}

/// Compare a replay against a decoded copy. The first persisted timing sample wins.
pub fn same_fact(mut stored: ObservationEvent, observed: &ObservationEvent) -> bool {
    stored.event_id.clone_from(&observed.event_id);
    if let (ObservationPayload::Approval(old), ObservationPayload::Approval(new)) =
        (&mut stored.payload, &observed.payload)
    {
        // Multiple candidates for one permission item can reach the same verdict
        // at different times. Keep attribution, verdict, reason and timing presence.
        stored.occurred_at_ms = observed.occurred_at_ms;
        stored.started_at_ms = observed.started_at_ms;
        old.eligible_at_ms = new.eligible_at_ms;
        if old.provider_started_at_ms.is_some() && new.provider_started_at_ms.is_some() {
            old.provider_started_at_ms = new.provider_started_at_ms;
        }
        if old.finished_at_ms.is_some() && new.finished_at_ms.is_some() {
            old.finished_at_ms = new.finished_at_ms;
        }
    }

    // Stable associations and initial permission snapshots can be replayed
    // by a later business continuation.
    if matches!(&observed.relation, Some(ObservationRelation::Link { .. }))
        || (matches!(
            &observed.relation,
            Some(ObservationRelation::ResolveTool(_))
        ) && ((observed.phase == ObservationPhase::Stage && observed.sequence <= 1)
            || (observed.phase == ObservationPhase::Completed && observed.sequence == 1)))
    {
        stored.occurred_at_ms = observed.occurred_at_ms;
    }
    stored == *observed
}

pub fn same_binding(original: &ObservationEvent, source: &ObservationEvent) -> bool {
    original.object_id == source.object_id
        && original.call_id == source.call_id
        && original.started_at_ms == source.started_at_ms
        && original.attribution == source.attribution
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_starts_at_ninety_percent_and_stops_at_low_water() {
        assert!(!cleanup_active(false, 89, 100));
        assert!(cleanup_active(false, 90, 100));
        assert!(cleanup_active(true, 81, 100));
        assert!(!cleanup_active(true, 80, 100));
        assert_eq!(cleanup_batch(90, 100, false), 10);
        assert_eq!(cleanup_batch(80, 100, false), 1);
        assert_eq!(cleanup_batch(80, 100, true), CLEANUP_BATCH_ROWS);
        assert_eq!(cleanup_batch(i64::MAX, 100, false), CLEANUP_BATCH_ROWS);
    }
}
