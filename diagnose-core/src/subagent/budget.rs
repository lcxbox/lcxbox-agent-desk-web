//! Call accounting: the main conversation's per-source ledger and the
//! per-activation quota of a subagent.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    pub model_calls: u64,
    pub tool_calls: u64,
    pub tokens: u64,
}

impl Usage {
    pub fn checked_add(self, other: Self) -> Result<Self, &'static str> {
        Ok(Self {
            model_calls: self
                .model_calls
                .checked_add(other.model_calls)
                .ok_or("model call counter exhausted")?,
            tool_calls: self
                .tool_calls
                .checked_add(other.tool_calls)
                .ok_or("tool call counter exhausted")?,
            tokens: self
                .tokens
                .checked_add(other.tokens)
                .ok_or("token counter exhausted")?,
        })
    }

    pub fn fits(self, ceiling: Self) -> bool {
        self.model_calls <= ceiling.model_calls
            && self.tool_calls <= ceiling.tool_calls
            && self.tokens <= ceiling.tokens
    }
}

/// Optional cumulative token limit; usage counters remain finite integers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Allowance {
    pub model_calls: u64,
    pub tool_calls: u64,
    pub tokens: Option<u64>,
}

impl Allowance {
    pub fn permits(self, usage: Usage) -> bool {
        usage.model_calls <= self.model_calls
            && usage.tool_calls <= self.tool_calls
            && self.tokens.is_none_or(|limit| usage.tokens <= limit)
    }

    pub fn has_model_capacity(self, usage: Usage) -> bool {
        usage.model_calls < self.model_calls && self.tokens.is_none_or(|limit| usage.tokens < limit)
    }
}

/// The main conversation's budget under one source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationLimits {
    pub total: Allowance,
    pub max_context_tokens: u64,
}

impl DelegationLimits {
    pub fn validate(self) -> Result<(), &'static str> {
        if self.total.model_calls == 0
            || self.total.tool_calls == 0
            || self.total.tokens == Some(0)
            || self.max_context_tokens < crate::MIN_MODEL_CONTEXT_TOKENS as u64
            || self.max_context_tokens > crate::MAX_MODEL_CONTEXT_TOKENS as u64
        {
            return Err("invalid delegation limits");
        }
        Ok(())
    }
}

/// Both actual usage and unresolved reservations count against admission.
/// Unknown provider usage must remain reserved until explicitly reconciled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetLedger {
    pub charged: Usage,
    pub outstanding: Usage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveError {
    Budget(BudgetDimension),
    InvalidLimits,
    ArithmeticOverflow,
}

fn exceeded_dimension(usage: Usage, limit: Allowance) -> BudgetDimension {
    if usage.model_calls > limit.model_calls {
        BudgetDimension::ModelCalls
    } else if usage.tool_calls > limit.tool_calls {
        BudgetDimension::ToolCalls
    } else {
        BudgetDimension::ModelTokens
    }
}

impl BudgetLedger {
    pub fn reserve(&mut self, limits: DelegationLimits, amount: Usage) -> Result<(), ReserveError> {
        limits.validate().map_err(|_| ReserveError::InvalidLimits)?;
        let outstanding = self
            .outstanding
            .checked_add(amount)
            .map_err(|_| ReserveError::ArithmeticOverflow)?;
        let total = self
            .charged
            .checked_add(outstanding)
            .map_err(|_| ReserveError::ArithmeticOverflow)?;
        if !limits.total.permits(total) {
            return Err(ReserveError::Budget(exceeded_dimension(
                total,
                limits.total,
            )));
        }
        self.outstanding = outstanding;
        Ok(())
    }

    /// The store locks the reservation and ledger together and settles each call once.
    pub fn settle(&mut self, reserved: Usage, actual: Usage) -> Result<(), &'static str> {
        let outstanding = Usage {
            model_calls: self
                .outstanding
                .model_calls
                .checked_sub(reserved.model_calls)
                .ok_or("missing model reservation")?,
            tool_calls: self
                .outstanding
                .tool_calls
                .checked_sub(reserved.tool_calls)
                .ok_or("missing tool reservation")?,
            tokens: self
                .outstanding
                .tokens
                .checked_sub(reserved.tokens)
                .ok_or("missing token reservation")?,
        };
        self.charged = self.charged.checked_add(actual)?;
        self.outstanding = outstanding;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetDimension {
    ModelCalls,
    ToolCalls,
    ModelTokens,
    ActiveTime,
    Slices,
    LedgerCapacity,
    Scheduled,
}

impl BudgetDimension {
    pub const ALL: [Self; 7] = [
        Self::ModelCalls,
        Self::ToolCalls,
        Self::ModelTokens,
        Self::ActiveTime,
        Self::Slices,
        Self::LedgerCapacity,
        Self::Scheduled,
    ];
    pub fn reason(self) -> &'static str {
        match self {
            Self::ModelCalls => "budget_model_calls",
            Self::ToolCalls => "budget_tool_calls",
            Self::ModelTokens => "budget_model_tokens",
            Self::ActiveTime => "budget_active_time",
            Self::Slices => "budget_slices",
            Self::LedgerCapacity => "budget_ledger_capacity",
            Self::Scheduled => "budget_scheduled",
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Self::ModelCalls => "The task's model-call budget is exhausted.",
            Self::ToolCalls => "The task's tool-call budget is exhausted.",
            Self::ModelTokens => "The task's model-token budget is exhausted.",
            Self::ActiveTime => "The task's cumulative active-time budget is exhausted.",
            Self::Slices => "The task's planning-segment budget is exhausted.",
            Self::LedgerCapacity => "The task's budget ledger has reached its capacity.",
            Self::Scheduled => "The scheduled execution's call budget is exhausted.",
        }
    }
}

/// The calls one subagent activation may still make. Each mailbox entry
/// that starts a new activation renews it; resumes and retries of the same
/// activation do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivationQuota {
    pub model_calls: u64,
    pub tool_calls: u64,
    pub model_calls_used: u64,
    pub tool_calls_used: u64,
}

impl ActivationQuota {
    /// Count one more call of `upper`, or report the exhausted dimension.
    pub fn admit(&mut self, upper: Usage) -> Result<(), BudgetDimension> {
        let model = self.model_calls_used.saturating_add(upper.model_calls);
        let tool = self.tool_calls_used.saturating_add(upper.tool_calls);
        if model > self.model_calls {
            return Err(BudgetDimension::ModelCalls);
        }
        if tool > self.tool_calls {
            return Err(BudgetDimension::ToolCalls);
        }
        self.model_calls_used = model;
        self.tool_calls_used = tool;
        Ok(())
    }

    pub fn exhausted(self) -> bool {
        self.model_calls_used >= self.model_calls
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_ledger_counts_outstanding_and_charged_usage() {
        let limits = DelegationLimits {
            total: Allowance {
                model_calls: 2,
                tool_calls: 20,
                tokens: Some(100),
            },
            max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS as u64,
        };
        let call = Usage {
            model_calls: 1,
            tool_calls: 0,
            tokens: 60,
        };
        let mut ledger = BudgetLedger::default();
        ledger.reserve(limits, call).unwrap();
        assert_eq!(
            ledger.reserve(limits, call),
            Err(ReserveError::Budget(BudgetDimension::ModelTokens))
        );
        ledger.settle(call, Usage { tokens: 10, ..call }).unwrap();
        ledger.reserve(limits, call).unwrap();
        assert_eq!(
            ledger.reserve(limits, call),
            Err(ReserveError::Budget(BudgetDimension::ModelCalls))
        );
        assert!(
            ledger
                .settle(
                    Usage {
                        tokens: 1000,
                        ..call
                    },
                    call
                )
                .is_err()
        );
        assert!(
            ledger
                .reserve(
                    DelegationLimits {
                        max_context_tokens: 0,
                        ..limits
                    },
                    call
                )
                .is_err()
        );
    }

    #[test]
    fn an_activation_admits_calls_until_one_dimension_runs_out() {
        let mut quota = ActivationQuota {
            model_calls: 2,
            tool_calls: 1,
            model_calls_used: 0,
            tool_calls_used: 0,
        };
        let model = Usage {
            model_calls: 1,
            tool_calls: 0,
            tokens: 1000,
        };
        let tool = Usage {
            model_calls: 0,
            tool_calls: 1,
            tokens: 0,
        };
        quota.admit(model).unwrap();
        quota.admit(tool).unwrap();
        assert_eq!(quota.admit(tool), Err(BudgetDimension::ToolCalls));
        quota.admit(model).unwrap();
        assert!(quota.exhausted());
        assert_eq!(quota.admit(model), Err(BudgetDimension::ModelCalls));
        assert_eq!(quota.model_calls_used, 2);
    }
}
