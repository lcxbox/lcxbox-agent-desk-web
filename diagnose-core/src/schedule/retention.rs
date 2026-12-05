//! Conversation timers must fire while their source session still exists.
//!
//! A `conversation_resume` task continues one stored conversation. Idle
//! sessions are reclaimed after the deployment's session retention window, so a
//! timer that fires later would find its input and evidence gone. Creation,
//! owner approval and activation therefore reject a one-time continuation whose
//! run falls outside the window minus a safety margin, and end a recurring one
//! no later than that limit. `fresh_task` schedules start a new context on
//! every run and are not bound by this rule.

use desk_agent_protocol::schedule::{ScheduleRule, ScheduleSpec};

/// One expiry sweep interval (both products sweep hourly) plus one hour of
/// slack, so a timer cannot land between a reclaim tick and its own run.
pub const SESSION_RETENTION_SAFETY_MARGIN_MS: i64 = 2 * 60 * 60 * 1_000;

/// The run falls outside the session retention window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionExceeded {
    /// Longest delay from now, in whole seconds, the current window accepts.
    pub max_delay_seconds: u64,
}

/// Longest accepted delay between now and the run, in milliseconds.
pub fn max_resume_delay_ms(retention_ms: i64) -> i64 {
    retention_ms
        .saturating_sub(SESSION_RETENTION_SAFETY_MARGIN_MS)
        .max(0)
}

/// Fits a published conversation timer into the retention window and returns
/// the spec to persist. A `once` run must fall inside the window. A bounded
/// interval ends no later than the window's limit, rounded down to a whole
/// second, and is rejected only when no run remains before that end. Callers
/// pass the result of publication validation; no other rule fits, a creation
/// draft such as `after_confirmation` included.
pub fn fit_resume_retention(
    spec: &ScheduleSpec,
    now_ms: i64,
    retention_ms: i64,
) -> Result<ScheduleSpec, RetentionExceeded> {
    let max_delay_ms = max_resume_delay_ms(retention_ms);
    let exceeded = || RetentionExceeded {
        max_delay_seconds: u64::try_from(max_delay_ms / 1_000).unwrap_or(0),
    };
    let mut fitted = spec.clone();
    match (&spec.rule, &mut fitted.until) {
        (ScheduleRule::Once { at }, _) => {
            let at = super::absolute(at).map_err(|_| exceeded())?;
            if super::millis(at).saturating_sub(now_ms) > max_delay_ms {
                return Err(exceeded());
            }
        }
        (ScheduleRule::Interval { .. }, Some(until)) => {
            let limit = now_ms
                .saturating_add(max_delay_ms)
                .div_euclid(1_000)
                .saturating_mul(1_000);
            let given = until
                .end_at
                .as_deref()
                .map(|end_at| super::absolute(end_at).map(super::millis))
                .transpose()
                .map_err(|_| exceeded())?;
            let end = given.map_or(limit, |given| given.min(limit));
            let end = super::utc_at(end).map_err(|_| exceeded())?;
            until.end_at = Some(format!("{end}Z"));
            if super::next_after(&fitted, now_ms)
                .map_err(|_| exceeded())?
                .is_none()
            {
                return Err(exceeded());
            }
        }
        _ => return Err(exceeded()),
    }
    Ok(fitted)
}

/// Retention window in milliseconds for a window configured in whole days.
pub fn retention_ms_from_days(days: u32) -> i64 {
    i64::from(days) * 24 * 60 * 60 * 1_000
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::schedule::ScheduleUntil;

    const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
    // Not a whole second, so the truncated end must round down.
    const NOW: i64 = 1_800_000_000_123;

    fn instant(ms: i64) -> String {
        format!("{:.0}", jiff::Timestamp::from_millisecond(ms).unwrap())
    }

    fn once_after(delay_ms: i64) -> ScheduleSpec {
        ScheduleSpec {
            schema_version: 1,
            rule: ScheduleRule::Once {
                at: instant(NOW - 123 + delay_ms),
            },
            until: None,
        }
    }

    fn every_minute(end_at: Option<i64>, max_runs: Option<u32>) -> ScheduleSpec {
        ScheduleSpec {
            schema_version: 1,
            rule: ScheduleRule::Interval {
                every_seconds: 60,
                anchor_at: instant(NOW - 123 + 60_000),
            },
            until: Some(ScheduleUntil {
                end_at: end_at.map(instant),
                max_runs,
            }),
        }
    }

    #[test]
    fn once_run_must_fall_inside_the_window_minus_margin() {
        let retention = retention_ms_from_days(30);
        let limit = 30 * DAY_MS - SESSION_RETENTION_SAFETY_MARGIN_MS;
        let fits = once_after(limit);
        assert_eq!(fit_resume_retention(&fits, NOW - 123, retention), Ok(fits));
        assert_eq!(
            fit_resume_retention(&once_after(limit + 1_000), NOW - 123, retention),
            Err(RetentionExceeded {
                max_delay_seconds: (limit / 1_000) as u64
            })
        );
    }

    #[test]
    fn a_recurring_end_is_truncated_to_the_window_in_whole_seconds() {
        let retention = retention_ms_from_days(1);
        let limit = (NOW + max_resume_delay_ms(retention)) / 1_000 * 1_000;
        let end_of = |spec: ScheduleSpec| spec.until.unwrap().end_at.unwrap();
        // A later end is cut to the window's whole-second limit.
        let fitted =
            fit_resume_retention(&every_minute(Some(NOW + 5 * DAY_MS), None), NOW, retention)
                .unwrap();
        assert_eq!(end_of(fitted.clone()), instant(limit));
        assert_eq!(fitted.rule, every_minute(None, None).rule);
        // Only max_runs: the server supplies the end.
        let fitted = fit_resume_retention(&every_minute(None, Some(3)), NOW, retention).unwrap();
        assert_eq!(end_of(fitted.clone()), instant(limit));
        assert_eq!(fitted.until.unwrap().max_runs, Some(3));
        // An earlier end is kept.
        let early = NOW - 123 + 10 * 60_000;
        let fitted =
            fit_resume_retention(&every_minute(Some(early), None), NOW, retention).unwrap();
        assert_eq!(end_of(fitted), instant(early));
    }

    #[test]
    fn a_recurring_timer_without_a_run_before_the_truncated_end_is_rejected() {
        // The window ends before the first run one minute from now.
        let retention = SESSION_RETENTION_SAFETY_MARGIN_MS + 30_000;
        assert_eq!(
            fit_resume_retention(&every_minute(None, Some(2)), NOW, retention),
            Err(RetentionExceeded {
                max_delay_seconds: 30
            })
        );
        let retention = SESSION_RETENTION_SAFETY_MARGIN_MS + 61_000;
        assert!(fit_resume_retention(&every_minute(None, Some(2)), NOW, retention).is_ok());
    }

    #[test]
    fn only_a_published_continuation_fits() {
        let retention = retention_ms_from_days(30);
        for rule in [
            ScheduleRule::AfterConfirmation {
                delay_seconds: 60,
                every_seconds: None,
            },
            ScheduleRule::AfterConfirmation {
                delay_seconds: 60,
                every_seconds: Some(60),
            },
            ScheduleRule::Daily {
                utc_time: "06:00:00".into(),
            },
        ] {
            let spec = ScheduleSpec {
                schema_version: 1,
                rule,
                until: None,
            };
            assert!(fit_resume_retention(&spec, NOW, retention).is_err());
        }
        // An unbounded interval is a fresh-task rule.
        let mut unbounded = every_minute(None, Some(1));
        unbounded.until = None;
        assert!(fit_resume_retention(&unbounded, NOW, retention).is_err());
    }

    #[test]
    fn a_window_shorter_than_the_margin_accepts_nothing() {
        assert_eq!(max_resume_delay_ms(60 * 60 * 1_000), 0);
        assert!(fit_resume_retention(&once_after(1_000), NOW - 123, 60 * 60 * 1_000).is_err());
        assert!(fit_resume_retention(&every_minute(None, Some(1)), NOW, 60 * 60 * 1_000).is_err());
    }
}
