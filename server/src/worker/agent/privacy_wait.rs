//! Bounds protected directory accesses even when a native call waits for consent.
mod macos;

use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_utils::error::DeskErrorCode;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::sync::LazyLock;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};

pub(super) use macos::protected_root;
const MAX_ROOTS: usize = 8;
const WAIT: Duration = Duration::from_secs(5);
#[cfg(target_os = "macos")]
static REGISTRY: LazyLock<Arc<Registry>> = LazyLock::new(|| Arc::new(Registry::default()));

#[derive(Default)]
struct Registry {
    roots: Mutex<HashMap<PathBuf, Arc<Access>>>,
}

#[derive(Clone, Copy)]
enum Phase {
    Registered(Instant),
    Accessing(Instant),
    NotStarted,
    TimedOut,
    Issuing,
}

pub(super) struct Access {
    phase: Mutex<Phase>,
    changed: watch::Sender<()>,
}

fn failure(kind: AgentErrorKind, message: &'static str, code: Option<DeskErrorCode>) -> AgentError {
    AgentError {
        kind,
        message: message.into(),
        retryable: kind == AgentErrorKind::HostAtCapacity,
        safe_for_model: true,
        error_code: code.map(|code| code.code()),
    }
}

fn pending() -> AgentError {
    failure(
        AgentErrorKind::Timeout,
        "A protected location is taking too long to respond on this Mac.",
        Some(DeskErrorCode::MAC_PRIVACY_PROMPT_PENDING),
    )
}

fn busy() -> AgentError {
    failure(
        AgentErrorKind::HostAtCapacity,
        "The device could not start the directory access in time. Try again shortly.",
        None,
    )
}

pub(super) fn denied(path: &Path, cause: &std::io::Error) -> Option<AgentError> {
    (cause.raw_os_error() == Some(libc::EPERM) && protected_root(path).is_some()).then(|| failure(
        AgentErrorKind::PermissionDenied,
        "This location may be protected by macOS privacy settings. Check the app and location in System Settings > Privacy & Security. On a managed Mac an administrator policy may apply.",
        Some(DeskErrorCode::MAC_PRIVACY_ACCESS_DENIED)))
}

impl Access {
    fn start(&self, wait: Duration) -> Result<(), AgentError> {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if !matches!(*phase, Phase::Registered(budget) if now < budget) {
            *phase = Phase::NotStarted;
            return Err(busy());
        }
        *phase = Phase::Accessing(now + wait);
        self.changed.send_replace(());
        Ok(())
    }

    pub(super) fn checkpoint(&self, issue: bool) -> Result<(), AgentError> {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*phase, Phase::Accessing(deadline) if Instant::now() < deadline) {
            if issue {
                *phase = Phase::Issuing;
            }
            Ok(())
        } else {
            *phase = Phase::TimedOut;
            Err(pending())
        }
    }

    fn next_deadline(&self) -> Result<Option<Instant>, AgentError> {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        match *phase {
            Phase::Issuing => Ok(None),
            Phase::Registered(t) | Phase::Accessing(t) if now < t => Ok(Some(t)),
            Phase::Registered(_) | Phase::NotStarted => {
                *phase = Phase::NotStarted;
                Err(busy())
            }
            Phase::Accessing(_) | Phase::TimedOut => {
                *phase = Phase::TimedOut;
                Err(pending())
            }
        }
    }
}

struct Registration {
    registry: Arc<Registry>,
    root: PathBuf,
    access: Arc<Access>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.registry
            .roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.root);
        self.access.changed.send_replace(());
    }
}

fn root_key(root: &Path) -> PathBuf {
    root.components()
        .map(|component| match component {
            std::path::Component::Normal(part) => part
                .to_str()
                .map(|text| std::ffi::OsString::from(text.to_ascii_lowercase()))
                .unwrap_or_else(|| part.to_os_string()),
            other => other.as_os_str().to_os_string(),
        })
        .collect()
}

impl Registry {
    async fn reserve(
        self: &Arc<Self>,
        root: &Path,
        budget: Instant,
    ) -> Result<Registration, AgentError> {
        let key = root_key(root);
        loop {
            let (mut changed, wake) = {
                let mut roots = self
                    .roots
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(current) = roots.get(&key) {
                    let changed = current.changed.subscribe();
                    let phase = current
                        .phase
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let now = Instant::now();
                    match *phase {
                        Phase::TimedOut => return Err(pending()),
                        Phase::Accessing(end) if now >= end => return Err(pending()),
                        _ if now >= budget => return Err(busy()),
                        Phase::Accessing(end) => (changed, end.min(budget)),
                        _ => (changed, budget),
                    }
                } else {
                    if Instant::now() >= budget || roots.len() >= MAX_ROOTS {
                        return Err(busy());
                    }
                    let access = Arc::new(Access {
                        phase: Mutex::new(Phase::Registered(budget)),
                        changed: watch::channel(()).0,
                    });
                    roots.insert(key.clone(), Arc::clone(&access));
                    return Ok(Registration {
                        registry: Arc::clone(self),
                        root: key,
                        access,
                    });
                }
            };
            tokio::select! {
                _ = changed.changed() => {},
                _ = tokio::time::sleep_until(wake.into()) => {},
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) async fn run<T: Send + 'static>(
    root: &Path,
    category: &'static str,
    work: impl FnOnce(&Access) -> Result<T, AgentError> + Send + 'static,
) -> Result<T, AgentError> {
    run_with(&REGISTRY, root, category, WAIT, start_thread, work).await
}

type DirectoryTask = Box<dyn FnOnce() + Send>;

fn start_thread(task: DirectoryTask) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("directory-access".into())
        .spawn(task)
        .map(drop)
}

async fn run_with<T: Send + 'static>(
    registry: &Arc<Registry>,
    root: &Path,
    category: &'static str,
    wait: Duration,
    spawn: impl FnOnce(DirectoryTask) -> std::io::Result<()>,
    work: impl FnOnce(&Access) -> Result<T, AgentError> + Send + 'static,
) -> Result<T, AgentError> {
    let started = Instant::now();
    let slot = registry.reserve(root, started + wait).await?;
    let access = Arc::clone(&slot.access);
    let (send, mut receive) = oneshot::channel();
    spawn(Box::new(move || {
        let result = slot.access.start(wait).and_then(|()| work(&slot.access));
        let outcome = match &result {
            Ok(_) => "completed",
            Err(err) if err.kind == AgentErrorKind::Timeout => "timed_out",
            Err(err) if err.kind == AgentErrorKind::PermissionDenied => "denied",
            Err(_) => "error",
        };
        log::info!(
            "Directory access root_category={category} elapsed_ms={} outcome={outcome}",
            started.elapsed().as_millis()
        );
        drop(slot);
        let _ = send.send(result);
    }))
    .map_err(|_| busy())?;
    let received = |r: Result<Result<T, AgentError>, oneshot::error::RecvError>| {
        r.unwrap_or_else(|_| {
            Err(failure(
                AgentErrorKind::Internal,
                "Directory resolution failed on the device.",
                None,
            ))
        })
    };
    let mut wake = started + wait;
    loop {
        tokio::select! {
            biased;
            r = &mut receive => return received(r),
            _ = tokio::time::sleep_until(wake.into()) => {
                match access.next_deadline()? {
                    Some(next) => wake = next,
                    None => return received(receive.await),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
