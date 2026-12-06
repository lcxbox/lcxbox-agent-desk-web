//! The upstream connection each worker-answered central request arrived on.
//!
//! Every upstream link (local signaling, the remote signal, the manager)
//! subscribes to the daemon's broadcast lane, so a reply sent there reaches all
//! of them. A reply that carries device data owed to one requester is instead
//! sent on that request's own connection, which the worker-message loop finds
//! here by `request_id`. The route holds the connection's sending half: once the
//! connection has ended, the send fails and a late reply is dropped.

use std::collections::HashMap;
use std::sync::Mutex;

use tokio::sync::mpsc::UnboundedSender;

#[derive(Default)]
pub struct ReplyRoutes {
    pending: Mutex<HashMap<String, UnboundedSender<String>>>,
}

impl ReplyRoutes {
    /// Answer `request_id` on `connection`. Refused while a live connection
    /// already waits on the same id, so one upstream cannot take over a reply
    /// owed to another. Routes of ended connections are discarded here.
    pub fn register(&self, request_id: &str, connection: &UnboundedSender<String>) -> bool {
        let mut pending = self.lock();
        pending.retain(|_, connection| !connection.is_closed());
        if pending.contains_key(request_id) {
            return false;
        }
        pending.insert(request_id.to_string(), connection.clone());
        true
    }

    /// The connection that waits on `request_id`; the route is consumed.
    pub fn take(&self, request_id: &str) -> Option<UnboundedSender<String>> {
        self.lock().remove(request_id)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, UnboundedSender<String>>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn a_route_is_taken_once_and_a_live_id_cannot_be_claimed_twice() {
        let routes = ReplyRoutes::default();
        let (first, mut first_rx) = unbounded_channel();
        let (second, _second_rx) = unbounded_channel();
        assert!(routes.register("r1", &first));
        assert!(!routes.register("r1", &second));
        routes.take("r1").unwrap().send("reply".into()).unwrap();
        assert_eq!(first_rx.try_recv().unwrap(), "reply");
        assert!(routes.take("r1").is_none());
        assert!(routes.register("r1", &second));
    }

    #[test]
    fn an_ended_connection_releases_its_routes() {
        let routes = ReplyRoutes::default();
        let (ended, ended_rx) = unbounded_channel();
        let (live, _live_rx) = unbounded_channel();
        assert!(routes.register("r1", &ended));
        drop(ended_rx);
        assert!(routes.register("r1", &live));
        assert_eq!(routes.lock().len(), 1);
    }
}
