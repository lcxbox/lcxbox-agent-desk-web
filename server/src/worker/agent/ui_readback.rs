//! The native worker owns a single retry allowance for the entire UI batch.
use super::native_ui_identity::{self, check_mutation};
use desk_agent_protocol::AgentError;
use desk_diagnose_core::application_batch::UiCheckState;
use desk_ipc_protocol::message::UiReadbackTuning;
use std::time::Duration;
use tokio::time::Instant;

pub(crate) struct AppliedUiAction {
    pub(crate) check: Option<UiCheckState>,
}

impl AppliedUiAction {
    // Native acceptance alone carries no observation of application state.
    pub(super) fn accepted() -> Self {
        Self { check: None }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ReadbackBudget {
    initial: Duration,
    retries: u32,
    remaining: Duration,
}

impl ReadbackBudget {
    pub(crate) fn new(tuning: UiReadbackTuning) -> Self {
        Self {
            initial: Duration::from_millis(tuning.initial_delay_ms.into()),
            retries: tuning.retries,
            remaining: Duration::from_millis(tuning.batch_budget_ms.into()),
        }
    }

    // Native handles never leave the serial executor. Only the verdict and
    // the updated allowance need to cross its 'static closure boundary.
    pub(super) fn run<T: Send + 'static>(
        &mut self,
        action: impl FnOnce(&mut Self) -> T + Send + 'static,
    ) -> Result<T, (AgentError, bool)> {
        let mut budget = *self;
        let (result, updated) =
            native_ui_identity::run_classified(move || Ok((action(&mut budget), budget)))
                .map_err(|failure| (failure.error, failure.started))?;
        *self = updated;
        Ok(result)
    }

    #[cfg(any(windows, target_os = "macos", test))]
    pub(super) fn verify_sync(
        &mut self,
        mut read: impl FnMut() -> Result<Option<bool>, AgentError>,
    ) -> Result<UiCheckState, AgentError> {
        futures::executor::block_on(self.verify(
            async || read(),
            async |delay| {
                std::thread::sleep(delay);
            },
        ))
    }

    // The caller supplies a read-only operation. An unavailable property is
    // distinct from a lost target or authorization, which aborts execution.
    pub(super) async fn verify(
        &mut self,
        mut read: impl AsyncFnMut() -> Result<Option<bool>, AgentError>,
        sleep: impl AsyncFn(Duration),
    ) -> Result<UiCheckState, AgentError> {
        let start = Instant::now();
        let mut count = 0;
        let mut extra = Duration::ZERO;
        let mut exhausted = false;
        let result = async {
            check_mutation()?;
            let observed = read().await?;
            check_mutation()?;
            if observed != Some(false) {
                return Ok(verdict(observed));
            }
            for i in 1..=self.retries {
                let target = self.initial * ((1 << i) - 1);
                let Some(wait) = target.checked_sub(start.elapsed()) else {
                    continue;
                };
                if wait >= self.remaining {
                    exhausted = true;
                    break;
                }
                let before = Instant::now();
                sleep(wait).await;
                check_mutation()?;
                if before.elapsed() >= self.remaining {
                    extra += before.elapsed();
                    self.remaining = Duration::ZERO;
                    exhausted = true;
                    break;
                }
                count += 1;
                let observed = read().await;
                let cost = before.elapsed();
                extra += cost;
                self.remaining = self.remaining.saturating_sub(cost);
                exhausted = self.remaining.is_zero();
                check_mutation()?;
                let observed = observed?;
                if observed != Some(false) || exhausted {
                    return Ok(verdict(observed));
                }
            }
            Ok(UiCheckState::Mismatched)
        }
        .await;
        tracing::debug!(
            count,
            extra_ms = extra.as_millis() as u64,
            exhausted,
            delayed_match = count > 0 && matches!(result, Ok(UiCheckState::Matched)),
            "UI action readback"
        );
        result.map_err(|mut error: AgentError| {
            error.message = "UI action was submitted but verification was interrupted. Effects may have occurred. Do not replay.".into();
            error.retryable = false;
            error
        })
    }

    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        Self::new(crate::model::settings::DEFAULT_UI_READBACK)
    }
}

fn verdict(observed: Option<bool>) -> UiCheckState {
    match observed {
        Some(true) => UiCheckState::Matched,
        Some(false) => UiCheckState::Mismatched,
        None => UiCheckState::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test(start_paused = true)]
    async fn samples_only_mismatches_on_the_original_timeline() {
        for (threshold, expected) in [
            (0, vec![0]),
            (100, vec![0, 50, 150]),
            (400, vec![0, 50, 150, 350]),
        ] {
            let mut budget = ReadbackBudget::fixture();
            let start = Instant::now();
            let mut times = Vec::new();
            let state = budget
                .verify(
                    async || {
                        times.push(start.elapsed().as_millis());
                        Ok(Some(start.elapsed().as_millis() >= threshold))
                    },
                    tokio::time::advance,
                )
                .await
                .unwrap();
            assert_eq!(times, expected);
            assert_eq!(
                state,
                if threshold == 400 {
                    UiCheckState::Mismatched
                } else {
                    UiCheckState::Matched
                }
            );
            assert_eq!(budget.remaining, Duration::from_secs(1) - start.elapsed());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_initial_sample_is_free_and_overdue_ticks_are_skipped() {
        let mut budget = ReadbackBudget::fixture();
        budget.remaining = Duration::from_millis(60);
        let mut reads = 0;
        let state = budget
            .verify(
                async || {
                    reads += 1;
                    if reads == 1 {
                        tokio::time::advance(Duration::from_millis(120)).await;
                        return Ok(Some(false));
                    }
                    tokio::time::advance(Duration::from_millis(10)).await;
                    Ok(Some(true))
                },
                tokio::time::advance,
            )
            .await
            .unwrap();
        assert_eq!(state, UiCheckState::Matched);
        assert_eq!(reads, 2);
        assert_eq!(budget.remaining, Duration::from_millis(20));
        let state = budget
            .verify(
                async || {
                    reads += 1;
                    Ok(Some(false))
                },
                tokio::time::advance,
            )
            .await
            .unwrap();
        assert_eq!(state, UiCheckState::Mismatched);
        assert_eq!(reads, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn oversleep_stops_before_sampling_and_unknown_replaces_mismatch() {
        let mut budget = ReadbackBudget::fixture();
        let reads = Cell::new(0);
        let read = async || {
            reads.set(reads.get() + 1);
            Ok((reads.get() == 1).then_some(false))
        };
        let state = budget
            .verify(&read, async |_| {
                tokio::time::advance(Duration::from_secs(1)).await
            })
            .await
            .unwrap();
        assert_eq!(state, UiCheckState::Mismatched);
        assert!(budget.remaining.is_zero());
        assert_eq!(reads.get(), 1);
        reads.set(0);
        let state = ReadbackBudget::fixture()
            .verify(read, tokio::time::advance)
            .await
            .unwrap();
        assert_eq!(state, UiCheckState::Unavailable);
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn revocation_during_wait_or_property_read_discards_the_verdict() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        for revoke_in_read in [false, true] {
            let allowed = Arc::new(AtomicBool::new(true));
            let guard = allowed.clone();
            native_ui_identity::run_guarded(
                move || {
                    let mut budget = ReadbackBudget::fixture();
                    let mut reads = 0;
                    let result = futures::executor::block_on(budget.verify(
                        async || {
                            reads += 1;
                            if revoke_in_read {
                                allowed.store(false, Ordering::SeqCst);
                            }
                            Ok(Some(revoke_in_read))
                        },
                        async |_| {
                            allowed.store(false, Ordering::SeqCst);
                        },
                    ));
                    let error = result.unwrap_err();
                    assert_eq!(reads, 1);
                    assert!(error.message.contains("was submitted"));
                    assert!(!error.message.contains("was not executed"));
                    assert!(!error.retryable);
                    Ok(())
                },
                move || {
                    if guard.load(Ordering::SeqCst) {
                        Ok(())
                    } else {
                        Err(AgentError {
                            kind: desk_agent_protocol::AgentErrorKind::Cancelled,
                            message: "mutation was not executed".into(),
                            retryable: false,
                            safe_for_model: true,
                            error_code: None,
                        })
                    }
                },
            )
            .unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_remaining_batch_allowance_still_permits_immediate_checks() {
        let mut budget = ReadbackBudget::new(UiReadbackTuning {
            initial_delay_ms: 50,
            retries: 3,
            batch_budget_ms: 80,
        });
        let start = Instant::now();
        let mut reads = 0;
        for expected in [
            UiCheckState::Matched,
            UiCheckState::Mismatched,
            UiCheckState::Matched,
        ] {
            let actual = budget
                .verify(
                    async || {
                        reads += 1;
                        Ok(Some(matches!(reads, 2 | 4)))
                    },
                    tokio::time::advance,
                )
                .await
                .unwrap();
            assert_eq!(actual, expected);
        }
        assert_eq!(reads, 4);
        assert_eq!(start.elapsed(), Duration::from_millis(50));
        assert_eq!(budget.remaining, Duration::from_millis(30));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_retry_consumes_the_remaining_batch_allowance() {
        let mut budget = ReadbackBudget::fixture();
        budget.remaining = Duration::from_millis(75);
        let mut reads = 0;
        let result = budget
            .verify(
                async || {
                    reads += 1;
                    if reads == 2 {
                        tokio::time::advance(Duration::from_millis(32)).await;
                    }
                    Ok(Some(false))
                },
                tokio::time::advance,
            )
            .await
            .unwrap();
        assert_eq!(result, UiCheckState::Mismatched);
        assert_eq!(reads, 2);
        assert!(budget.remaining.is_zero());
    }

    #[test]
    fn zero_budget_or_retries_keeps_the_first_sample() {
        for (batch_budget_ms, retries) in [(0, 3), (500, 0)] {
            let mut budget = ReadbackBudget::new(UiReadbackTuning {
                initial_delay_ms: 50,
                retries,
                batch_budget_ms,
            });
            let mut reads = 0;
            assert_eq!(
                budget
                    .verify_sync(|| {
                        reads += 1;
                        Ok(Some(false))
                    })
                    .unwrap(),
                UiCheckState::Mismatched
            );
            assert_eq!(reads, 1);
        }
    }
}
