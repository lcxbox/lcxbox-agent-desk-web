//! Limits on how many subagents a main conversation keeps and how much one
//! subagent may do after each message or task it receives.
use desk_agent_protocol::ai_agent::subagent_policy::{SubAgentLimits, SubAgentPolicy};

pub const DEFAULT_SUBAGENTS_PER_ROOT: u32 = 16;
pub const MAX_SUBAGENTS_PER_ROOT: u32 = 64;
pub const DEFAULT_ACTIVATION_MODEL_CALLS: u32 = 1_000;
pub const DEFAULT_ACTIVATION_TOOL_CALLS: u32 = 2_000;
pub const MAX_ACTIVATION_CALLS: u32 = 10_000;
const SCHEMA_VERSION: u16 = 3;

pub fn initial() -> SubAgentPolicy {
    SubAgentPolicy {
        schema_version: SCHEMA_VERSION,
        revision: 0,
        limits: SubAgentLimits {
            max_subagents_per_root: DEFAULT_SUBAGENTS_PER_ROOT,
            activation_model_calls: DEFAULT_ACTIVATION_MODEL_CALLS,
            activation_tool_calls: DEFAULT_ACTIVATION_TOOL_CALLS,
        },
    }
}

pub fn validate_limits(limits: SubAgentLimits) -> Result<(), &'static str> {
    if !(1..=MAX_SUBAGENTS_PER_ROOT).contains(&limits.max_subagents_per_root)
        || !(1..=MAX_ACTIVATION_CALLS).contains(&limits.activation_model_calls)
        || !(1..=MAX_ACTIVATION_CALLS).contains(&limits.activation_tool_calls)
    {
        return Err("invalid subagent limits");
    }
    Ok(())
}

pub fn validate(policy: &SubAgentPolicy) -> Result<(), &'static str> {
    if policy.schema_version != SCHEMA_VERSION {
        return Err("invalid subagent policy version");
    }
    validate_limits(policy.limits)
}

pub fn candidate(
    current: &SubAgentPolicy,
    limits: SubAgentLimits,
) -> Result<SubAgentPolicy, &'static str> {
    validate(current)?;
    validate_limits(limits)?;
    Ok(SubAgentPolicy {
        schema_version: SCHEMA_VERSION,
        revision: current
            .revision
            .checked_add(1)
            .ok_or("subagent policy revision exhausted")?,
        limits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_are_bounded_positive_integers() {
        let current = initial();
        assert_eq!(
            serde_json::to_value(current.limits).unwrap(),
            serde_json::json!({
                "maxSubagentsPerRoot": 16,
                "activationModelCalls": 1000,
                "activationToolCalls": 2000
            })
        );
        let with = |change: fn(&mut SubAgentLimits, u32), value| {
            let mut limits = current.limits;
            change(&mut limits, value);
            candidate(&current, limits)
        };
        let changes: [fn(&mut SubAgentLimits, u32); 3] = [
            |limits, value| limits.max_subagents_per_root = value,
            |limits, value| limits.activation_model_calls = value,
            |limits, value| limits.activation_tool_calls = value,
        ];
        for change in changes {
            assert_eq!(with(change, 1).unwrap().revision, 1);
            assert!(with(change, 0).is_err());
        }
        assert!(with(changes[0], MAX_SUBAGENTS_PER_ROOT).is_ok());
        assert!(with(changes[0], MAX_SUBAGENTS_PER_ROOT + 1).is_err());
        assert!(with(changes[1], MAX_ACTIVATION_CALLS + 1).is_err());
        assert!(
            candidate(
                &SubAgentPolicy {
                    revision: u64::MAX,
                    ..current.clone()
                },
                current.limits
            )
            .is_err()
        );
        assert!(
            validate(&SubAgentPolicy {
                schema_version: 2,
                ..current
            })
            .is_err()
        );
    }
}
