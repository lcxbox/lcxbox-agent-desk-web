//! Exclusive, request-local preparation timings. No request content is retained.
use std::{
    collections::BTreeMap,
    fmt::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const TARGET: &str = "agent_request_timing";

#[derive(Clone, Debug, Default)]
pub struct RequestTiming(Option<Arc<Mutex<Clock>>>);

#[derive(Debug)]
struct Clock {
    call_id: String,
    last: Instant,
    active: Option<&'static str>,
    totals: BTreeMap<&'static str, (u32, Duration)>,
}

impl Clock {
    fn new(call_id: &str, now: Instant) -> Self {
        Self {
            call_id: call_id.to_owned(),
            last: now,
            active: Some("setup"),
            totals: BTreeMap::from([("setup", (1, Duration::ZERO))]),
        }
    }

    fn switch(&mut self, next: Option<&'static str>, now: Instant) -> Option<&'static str> {
        let previous = self.active?;
        self.totals.entry(previous).or_default().1 += now.duration_since(self.last);
        self.last = now;
        self.active = next;
        Some(previous)
    }

    fn enter(&mut self, name: &'static str, now: Instant) -> Option<&'static str> {
        let previous = self.switch(Some(name), now)?;
        self.totals.entry(name).or_default().0 += 1;
        Some(previous)
    }

    fn finish(&mut self, outbound: bool, now: Instant) -> Option<String> {
        let last = self.switch(None, now)?;
        let total: Duration = self.totals.values().map(|(_, elapsed)| *elapsed).sum();
        let mut line = format!(
            "[request-timing] call_id={} outbound={outbound} last={last} total_ms={}",
            self.call_id,
            total.as_millis()
        );
        for (name, (count, elapsed)) in &self.totals {
            let _ = write!(line, " {name}_ms={} {name}_n={count}", elapsed.as_millis());
        }
        Some(line)
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        if let Some(line) = self.finish(false, Instant::now()) {
            log::info!(target: TARGET, "{line}");
        }
    }
}

impl RequestTiming {
    pub(crate) fn start(call_id: Option<&str>) -> Self {
        if !log::log_enabled!(target: TARGET, log::Level::Info) {
            return Self::default();
        }
        Self(Some(Arc::new(Mutex::new(Clock::new(
            call_id.unwrap_or("-"),
            Instant::now(),
        )))))
    }

    pub fn step(&self, name: &'static str) {
        self.step_at(name, Instant::now());
    }

    /// Use an existing monotonic boundary when an operation returns both stages together.
    pub fn step_at(&self, name: &'static str, at: Instant) {
        if let Some(clock) = &self.0
            && let Ok(mut clock) = clock.lock()
        {
            clock.enter(name, at);
        }
    }

    /// The request has one sequential owner, including across await points.
    /// Resuming a parent does not count as another invocation.
    pub fn scope(&self, name: &'static str) -> TimingScope {
        let previous = self
            .0
            .as_ref()
            .and_then(|clock| clock.lock().ok()?.enter(name, Instant::now()));
        TimingScope {
            timing: self.clone(),
            previous,
        }
    }

    pub fn measure<T>(&self, name: &'static str, f: impl FnOnce() -> T) -> T {
        let _scope = self.scope(name);
        f()
    }

    pub fn outbound(&self) {
        let line = self
            .0
            .as_ref()
            .and_then(|clock| clock.lock().ok()?.finish(true, Instant::now()));
        if let Some(line) = line {
            log::info!(target: TARGET, "{line}");
        }
    }
}

#[must_use]
pub struct TimingScope {
    timing: RequestTiming,
    previous: Option<&'static str>,
}

impl Drop for TimingScope {
    fn drop(&mut self) {
        if let Some(clock) = &self.timing.0
            && let Ok(mut clock) = clock.lock()
        {
            clock.switch(self.previous, Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_work_is_exclusive_and_repeated_calls_accumulate() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut clock = Clock::new("call_a", start);
        clock.enter("context", at(2));
        let parent = clock.enter("candidate", at(7));
        clock.switch(parent, at(17));
        let parent = clock.enter("candidate", at(18));
        clock.switch(parent, at(23));
        let line = clock.finish(true, at(26)).unwrap();
        assert_eq!(
            line,
            "[request-timing] call_id=call_a outbound=true last=context total_ms=26 candidate_ms=15 candidate_n=2 context_ms=9 context_n=1 setup_ms=2 setup_n=1"
        );
        assert!(clock.finish(false, at(50)).is_none());
    }

    #[test]
    fn clones_share_a_single_summary_and_early_exit_is_separate() {
        let request = || {
            RequestTiming(Some(Arc::new(Mutex::new(Clock::new(
                "call",
                Instant::now(),
            )))))
        };
        let first = request();
        let second = request();
        first.step("planning");
        first.clone().measure("base", || {});
        first.measure("base", || {});
        let line = first
            .0
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .finish(false, Instant::now())
            .unwrap();
        assert!(line.contains("outbound=false last=planning"));
        assert!(line.contains("base_n=2"));
        assert!(line.contains("planning_n=1"));
        second.clone().outbound();
        assert!(second.0.unwrap().lock().unwrap().active.is_none());
        assert_eq!(RequestTiming::default().measure("base", || 7), 7);
    }
}
