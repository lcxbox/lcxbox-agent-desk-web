//! Native element identities live on one persistent thread, independently of
//! observation snapshots and authorization leases. Native handles never cross
//! threads (in particular, UIA interfaces never outlive their COM apartment).

use std::sync::OnceLock;
use std::time::Duration;
mod executor;
pub(crate) use executor::{NativeExecutionError, check_mutation};

use desk_agent_protocol::{AgentError, AgentErrorKind};

fn error(message: &str) -> AgentError {
    AgentError {
        kind: AgentErrorKind::SessionUnavailable,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

pub(crate) fn run<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, AgentError> + Send + 'static,
) -> Result<T, AgentError> {
    run_impl(operation, None, Duration::from_secs(10)).map_err(|failure| failure.error)
}

pub(crate) fn run_classified<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, AgentError> + Send + 'static,
) -> Result<T, NativeExecutionError> {
    run_impl(operation, None, Duration::from_secs(10))
}

pub(crate) fn run_guarded<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, AgentError> + Send + 'static,
    guard: impl Fn() -> Result<(), AgentError> + Send + 'static,
) -> Result<T, NativeExecutionError> {
    run_impl(operation, Some(Box::new(guard)), Duration::from_secs(10))
}

thread_local! {
    static SAMPLE_DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

pub(super) fn sample_deadline() -> Option<std::time::Instant> {
    SAMPLE_DEADLINE.get()
}

pub(super) fn run_until<T: Send + 'static>(
    deadline: std::time::Instant,
    operation: impl FnOnce() -> Result<T, AgentError> + Send + 'static,
) -> Result<T, AgentError> {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return Err(error("UI sample deadline elapsed"));
    }
    run_impl(
        move || {
            if std::time::Instant::now() >= deadline {
                return Err(error("UI sample deadline elapsed"));
            }
            struct Clear;
            impl Drop for Clear {
                fn drop(&mut self) {
                    SAMPLE_DEADLINE.set(None);
                }
            }
            SAMPLE_DEADLINE.set(Some(deadline));
            let _clear = Clear;
            operation()
        },
        None,
        remaining,
    )
    .map_err(|failure| failure.error)
}

fn run_impl<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, AgentError> + Send + 'static,
    guard: Option<executor::MutationGuard>,
    timeout: Duration,
) -> Result<T, NativeExecutionError> {
    if executor::is_current() {
        executor::check_mutation().map_err(NativeExecutionError::maybe_started)?;
        if let Some(guard) = guard {
            return executor::with_guard(guard, operation)
                .map_err(NativeExecutionError::maybe_started);
        }
        return operation().map_err(NativeExecutionError::maybe_started);
    }
    static THREAD: OnceLock<Result<executor::Executor, String>> = OnceLock::new();
    let executor = THREAD
        .get_or_init(|| {
            executor::Executor::new(|| {
                #[cfg(windows)]
                {
                    // Keep COM alive for the lifetime of the retained UIA handles.
                    unsafe {
                        windows::Win32::System::Com::CoInitializeEx(
                            None,
                            windows::Win32::System::Com::COINIT_MULTITHREADED,
                        )
                    }
                    .is_ok()
                }
                #[cfg(not(windows))]
                {
                    true
                }
            })
        })
        .as_ref()
        .map_err(|_| {
            NativeExecutionError::not_started(error("native UI thread could not start"))
        })?;
    executor.run_classified(timeout, operation, guard)
}
#[cfg(any(windows, target_os = "macos", test))]
pub(super) trait NativeElement {
    fn same_element(&self, other: &Self) -> bool;
    /// Transient permission/transport errors must never count as destruction.
    fn definitely_destroyed(&self) -> bool;
}

#[cfg(any(windows, target_os = "macos", test))]
struct Entry<T> {
    process_id: u32,
    process_start: u64,
    key: Vec<u8>,
    element: T,
    id: String,
    window: Option<isize>,
}

#[cfg(any(windows, target_os = "macos", test))]
pub(super) struct IdentityStore<T> {
    entries: Vec<Entry<T>>,
    limit: usize,
    sweep: usize,
}

#[cfg(any(windows, target_os = "macos", test))]
impl<T: NativeElement> IdentityStore<T> {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            entries: Vec::new(),
            limit,
            sweep: 0,
        }
    }

    pub(super) fn get(&mut self, id: &str, process_id: u32, process_start: u64) -> Option<T>
    where
        T: Clone,
    {
        let index = self.entries.iter().position(|entry| {
            entry.id == id && entry.process_id == process_id && entry.process_start == process_start
        })?;
        if self.entries[index].element.definitely_destroyed() {
            self.entries.remove(index);
            return None;
        }
        Some(self.entries[index].element.clone())
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn retained_ids(&self) -> std::collections::HashSet<String> {
        self.entries.iter().map(|entry| entry.id.clone()).collect()
    }

    /// Only native window roots can acquire this extra binding. Never use a
    /// missing entry, a detached child, or an accessibility error as closure.
    pub(super) fn bind_window(&mut self, id: &str, resolve: impl FnOnce() -> Option<isize>) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id)
            && entry.window.is_none()
        {
            entry.window = resolve();
        }
    }

    pub(super) fn destroyed_window(
        &self,
        id: &str,
        pid: u32,
        start: u64,
        native_absent: impl FnOnce(isize) -> bool,
    ) -> bool {
        let Some(entry) = self.entries.iter().find(|entry| {
            entry.id == id && entry.process_id == pid && entry.process_start == start
        }) else {
            return false;
        };
        entry.window.is_some_and(native_absent) && entry.element.definitely_destroyed()
    }

    pub(super) fn identify(
        &mut self,
        process_id: u32,
        process_start: u64,
        key: Vec<u8>,
        element: T,
    ) -> Result<String, AgentError> {
        self.entries
            .retain(|e| e.process_id != process_id || e.process_start == process_start);
        let same = self.entries.iter().position(|e| {
            e.process_id == process_id
                && e.process_start == process_start
                && e.key == key
                && e.element.same_element(&element)
        });
        if let Some(index) = same {
            if !self.entries[index].element.definitely_destroyed() {
                return Ok(self.entries[index].id.clone());
            }
            self.entries.remove(index);
        }
        if self.entries.len() >= self.limit {
            // Bounded cleanup; never evict a live identity to make room.
            for _ in 0..32.min(self.entries.len()) {
                self.sweep %= self.entries.len();
                if self.entries[self.sweep].element.definitely_destroyed() {
                    self.entries.remove(self.sweep);
                    break;
                }
                self.sweep += 1;
            }
        }
        if self.entries.len() >= self.limit {
            return Err(AgentError {
                kind: AgentErrorKind::OutputLimitExceeded,
                message: "native UI identity capacity reached; live element IDs were preserved"
                    .into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            });
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.entries.push(Entry {
            process_id,
            process_start,
            key,
            element,
            id: id.clone(),
            window: None,
        });
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    #[derive(Clone)]
    struct Element {
        identity: u32,
        dead: Rc<Cell<bool>>,
    }
    impl NativeElement for Element {
        fn same_element(&self, other: &Self) -> bool {
            self.identity == other.identity
        }
        fn definitely_destroyed(&self) -> bool {
            self.dead.get()
        }
    }
    fn element(identity: u32) -> Element {
        Element {
            identity,
            dead: Rc::new(Cell::new(false)),
        }
    }
    #[test]
    fn ui_retirement_requires_the_bound_window_and_original_process() {
        let mut store = IdentityStore::new(4);
        let root = element(1);
        let child = element(2);
        let id = store.identify(10, 20, vec![1], root.clone()).unwrap();
        let other = store.identify(10, 20, vec![2], child.clone()).unwrap();
        store.bind_window(&id, || Some(42));
        let absent = |window| window == 42;
        assert!(!store.destroyed_window(&id, 10, 20, absent));
        root.dead.set(true);
        child.dead.set(true);
        assert!(!store.destroyed_window(&other, 10, 20, |_| panic!()));
        assert!(!store.destroyed_window(&id, 10, 21, |_| panic!()));
        assert!(!store.destroyed_window(&id, 11, 20, |_| panic!()));
        assert!(!store.destroyed_window(&id, 10, 20, |_| false));
        assert!(store.destroyed_window(&id, 10, 20, absent));
        assert!(store.get(&id, 10, 20).is_none());
        assert!(!store.destroyed_window(&id, 10, 20, |_| panic!()));
    }
    #[test]
    fn identity_survives_repeated_observation_but_not_destruction_or_process_restart() {
        let mut store = IdentityStore::new(8);
        let first = element(1);
        let id = store.identify(10, 20, vec![1], first.clone()).unwrap();
        assert_eq!(store.identify(10, 20, vec![1], first.clone()).unwrap(), id);
        assert!(store.get(&id, 10, 20).is_some());
        assert!(store.get(&id, 11, 20).is_none());
        assert!(store.get(&id, 10, 21).is_none());
        first.dead.set(true);
        assert!(store.get(&id, 10, 20).is_none());
        let rebuilt = store.identify(10, 20, vec![1], element(1)).unwrap();
        assert_ne!(
            id, rebuilt,
            "even a recycled native key cannot resurrect the old ID"
        );
        assert_ne!(
            rebuilt,
            store.identify(10, 21, vec![1], element(1)).unwrap()
        );
    }
    #[test]
    fn collisions_and_capacity_never_retarget_or_evict_live_elements() {
        let mut store = IdentityStore::new(2);
        let a = element(1);
        let id = store.identify(1, 1, vec![7], a.clone()).unwrap();
        assert_ne!(id, store.identify(1, 1, vec![7], element(2)).unwrap());
        assert!(store.identify(1, 1, vec![9], element(3)).is_err());
        assert_eq!(id, store.identify(1, 1, vec![7], a).unwrap());
    }
    #[test]
    fn native_calls_share_a_thread_and_nested_calls_do_not_deadlock() {
        let a = run(|| Ok(std::thread::current().id())).unwrap();
        let b = run(|| run(|| Ok(std::thread::current().id()))).unwrap();
        assert_eq!(a, b);
    }
}
