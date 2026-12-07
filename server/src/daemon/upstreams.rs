//! Socket registration and browser ownership for the host's signaling links.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::UnboundedSender;

#[derive(Default)]
pub struct Upstreams {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    links: HashMap<Arc<str>, Link>,
    browsers: HashMap<String, Owner>,
}

struct Link {
    manager: bool,
    sender: UnboundedSender<String>,
}

#[derive(Clone)]
pub struct Owner {
    pub identity: Arc<str>,
    pub active: bool,
}

pub struct Registration {
    upstreams: Arc<Upstreams>,
    identity: Arc<str>,
    sender: UnboundedSender<String>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut state = self.upstreams.state.lock().unwrap();
        if let Entry::Occupied(link) = state.links.entry(self.identity.clone())
            && link.get().sender.same_channel(&self.sender)
        {
            link.remove();
        }
    }
}

impl Upstreams {
    pub fn register(
        self: &Arc<Self>,
        identity: Arc<str>,
        manager: bool,
        sender: UnboundedSender<String>,
    ) -> Registration {
        self.state.lock().unwrap().links.insert(
            identity.clone(),
            Link {
                manager,
                sender: sender.clone(),
            },
        );
        Registration {
            upstreams: self.clone(),
            identity,
            sender,
        }
    }

    pub fn claim(&self, id: &str, identity: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Some(owner) = state.browsers.get(id) {
            if owner.identity.as_ref() != identity {
                log::warn!("[proxy] Ignoring a browser frame from a different signaling authority");
                return false;
            }
            return owner.active;
        }
        let Some((identity, _)) = state.links.get_key_value(identity) else {
            return false;
        };
        let owner = Owner {
            identity: identity.clone(),
            active: true,
        };
        state.browsers.insert(id.to_owned(), owner);
        true
    }

    pub fn owner_of(&self, id: &str) -> Option<Owner> {
        self.state.lock().unwrap().browsers.get(id).cloned()
    }

    pub fn end(&self, id: &str, identity: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Some(owner) = state.browsers.get_mut(id)
            && owner.active
            && owner.identity.as_ref() == identity
        {
            owner.active = false;
            return true;
        }
        false
    }

    pub fn to_browser(&self, id: &str, text: String) {
        let state = self.state.lock().unwrap();
        let link = state
            .browsers
            .get(id)
            .filter(|owner| owner.active)
            .and_then(|owner| state.links.get(&owner.identity));
        deliver(link, text);
    }

    pub fn to_central(&self, identity: &str, text: String) {
        deliver(self.state.lock().unwrap().links.get(identity), text);
    }

    pub fn to_manager(&self, text: String) {
        let state = self.state.lock().unwrap();
        deliver(state.links.values().find(|link| link.manager), text);
    }

    pub fn to_all(&self, text: String) {
        for link in self.state.lock().unwrap().links.values() {
            deliver(Some(link), text.clone());
        }
    }
}

fn deliver(link: Option<&Link>, text: String) {
    if !link.is_some_and(|link| link.sender.send(text).is_ok()) {
        log::debug!("[proxy] Dropping frame without a connected recipient");
    }
}

#[cfg(test)]
pub(crate) struct TestUpstream {
    _registration: Registration,
    pub sender: UnboundedSender<String>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<String>,
}

#[cfg(test)]
impl TestUpstream {
    pub(crate) fn new(upstreams: &Arc<Upstreams>, identity: &str) -> Self {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let registration = upstreams.register(identity.into(), false, sender.clone());
        Self {
            _registration: registration,
            sender,
            receiver,
        }
    }
}

#[cfg(test)]
impl std::ops::Deref for TestUpstream {
    type Target = tokio::sync::mpsc::UnboundedReceiver<String>;

    fn deref(&self) -> &Self::Target {
        &self.receiver
    }
}

#[cfg(test)]
impl std::ops::DerefMut for TestUpstream {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.receiver
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn failed_connection_drops_its_queue_before_a_retry() {
        fn dial(upstreams: &Arc<Upstreams>) -> Result<(), &'static str> {
            let (tx, _socket) = unbounded_channel();
            let _registration = upstreams.register("manager".into(), true, tx);
            upstreams.to_manager("queued during upgrade".into());
            Err("upgrade refused")
        }

        let upstreams = Arc::new(Upstreams::default());
        assert!(dial(&upstreams).is_err());
        assert!(!upstreams.claim("browser", "manager"));
        let (tx, mut retry) = unbounded_channel();
        let _retry = upstreams.register("manager".into(), true, tx);
        assert!(retry.try_recv().is_err());
        upstreams.to_manager("new request".into());
        assert_eq!(retry.try_recv().unwrap(), "new request");
    }

    #[test]
    fn replacement_and_browser_lifetimes_are_independent() {
        let upstreams = Arc::new(Upstreams::default());
        let (old, mut old_rx) = unbounded_channel();
        let (manager, mut manager_rx) = unbounded_channel();
        let (remote, mut remote_rx) = unbounded_channel();
        let old_guard = upstreams.register("manager".into(), true, old);
        let _remote_guard = upstreams.register("remote".into(), false, remote);
        assert!(upstreams.claim("b", "manager"));
        let manager_guard = upstreams.register("manager".into(), true, manager);
        drop(old_guard);
        upstreams.to_browser("b", "result".into());
        upstreams.to_manager("audit".into());
        upstreams.to_central("remote", "turn".into());
        upstreams.to_all("ready".into());
        assert!(old_rx.try_recv().is_err());
        for expected in ["result", "audit", "ready"] {
            assert_eq!(manager_rx.try_recv().unwrap(), expected);
        }
        for expected in ["turn", "ready"] {
            assert_eq!(remote_rx.try_recv().unwrap(), expected);
        }
        drop(manager_guard);
        assert!(!upstreams.claim("b", "remote"));
        assert!(!upstreams.end("b", "remote"));
        let (manager, mut manager_rx) = unbounded_channel();
        let _reconnected = upstreams.register("manager".into(), true, manager);
        upstreams.to_browser("b", "after reconnect".into());
        assert_eq!(manager_rx.try_recv().unwrap(), "after reconnect");
        assert!(upstreams.end("b", "manager"));
        assert!(!upstreams.claim("b", "manager"));
        assert!(!upstreams.claim("b", "remote"));
        upstreams.to_browser("b", "late".into());
        assert!(manager_rx.try_recv().is_err());
        assert!(remote_rx.try_recv().is_err());
    }
}
