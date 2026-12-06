//! The upstream connection each worker-answered central request arrived on.
//!
//! Every upstream link (local signaling, the remote signal, the manager)
//! subscribes to the daemon's broadcast lane, so a reply sent there reaches all
//! of them. A reply that carries device data owed to one requester is instead
//! sent on that request's own connection.
//!
//! Each dispatch goes to the worker under an id of its own, so a late reply
//! only ever finds the route of the dispatch that produced it, never a newer
//! request that reuses the central's id. The route holds the connection's
//! sending half: once the connection has ended the send fails and the reply is
//! dropped. A route is finished by the worker's reply or by the end of the
//! worker instance it went to, which answers the requester with the failure
//! recorded at dispatch.

use std::collections::HashMap;
use std::sync::Mutex;

use desk_ipc_protocol::message::WorkerKey;
use tokio::sync::mpsc::UnboundedSender;

use crate::daemon::worker_manager::WorkerIncarnation;

pub struct Route {
    /// The id the central asked under, restored on the way out.
    pub request_id: String,
    pub connection: UnboundedSender<String>,
    /// The frame owed to the requester when the worker leaves without answering.
    pub worker_lost: String,
    worker: Option<(Option<WorkerKey>, WorkerIncarnation)>,
}

#[derive(Default)]
pub struct ReplyRoutes {
    pending: Mutex<HashMap<String, Route>>,
}

impl ReplyRoutes {
    /// Answer `request_id` on `connection`, returning the id to dispatch the
    /// work under. Refused while a live connection already waits on the same
    /// id, so one upstream cannot take over a reply owed to another. Routes of
    /// ended connections are discarded here.
    pub fn register(
        &self,
        request_id: &str,
        connection: &UnboundedSender<String>,
        worker_lost: String,
    ) -> Option<String> {
        let mut pending = self.lock();
        pending.retain(|_, route| !route.connection.is_closed());
        if pending.values().any(|route| route.request_id == request_id) {
            return None;
        }
        let dispatch_id = uuid::Uuid::new_v4().to_string();
        pending.insert(
            dispatch_id.clone(),
            Route {
                request_id: request_id.to_string(),
                connection: connection.clone(),
                worker_lost,
                worker: None,
            },
        );
        Some(dispatch_id)
    }

    /// Record the worker instance a dispatch was handed to.
    pub fn bind_worker(
        &self,
        dispatch_id: &str,
        key: Option<&WorkerKey>,
        incarnation: WorkerIncarnation,
    ) {
        if let Some(route) = self.lock().get_mut(dispatch_id) {
            route.worker = Some((key.cloned(), incarnation));
        }
    }

    /// The route of `dispatch_id`; it is consumed.
    pub fn take(&self, dispatch_id: &str) -> Option<Route> {
        self.lock().remove(dispatch_id)
    }

    /// The routes of dispatches the given worker instance never answered.
    pub fn take_bound_to(
        &self,
        key: Option<&WorkerKey>,
        incarnation: WorkerIncarnation,
    ) -> Vec<Route> {
        let mut pending = self.lock();
        let ids: Vec<String> = pending
            .iter()
            .filter(|(_, route)| {
                route
                    .worker
                    .as_ref()
                    .is_some_and(|(k, i)| k.as_ref() == key && *i == incarnation)
            })
            .map(|(id, _)| id.clone())
            .collect();
        ids.iter().filter_map(|id| pending.remove(id)).collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Route>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn a_dispatch_is_answered_once_and_a_live_id_cannot_be_claimed_twice() {
        let routes = ReplyRoutes::default();
        let (first, _first_rx) = unbounded_channel();
        let (second, _second_rx) = unbounded_channel();
        let dispatch = routes.register("r1", &first, "lost".into()).unwrap();
        assert_ne!(dispatch, "r1");
        assert!(routes.register("r1", &second, "lost".into()).is_none());
        let route = routes.take(&dispatch).unwrap();
        assert_eq!(route.request_id, "r1");
        assert!(route.connection.same_channel(&first));
        assert!(routes.take(&dispatch).is_none());
        assert!(routes.register("r1", &second, "lost".into()).is_some());
    }

    #[test]
    fn a_reused_id_after_a_disconnect_gets_a_new_dispatch() {
        let routes = ReplyRoutes::default();
        let (ended, ended_rx) = unbounded_channel();
        let (live, _live_rx) = unbounded_channel();
        let old = routes.register("r1", &ended, "lost".into()).unwrap();
        drop(ended_rx);
        let new = routes.register("r1", &live, "lost".into()).unwrap();
        assert_ne!(old, new);
        assert!(routes.take(&old).is_none());
        assert!(routes.take(&new).unwrap().connection.same_channel(&live));
    }

    #[test]
    fn only_the_departed_worker_instance_ends_its_routes() {
        let routes = ReplyRoutes::default();
        let (connection, _rx) = unbounded_channel();
        let old_worker = routes.register("a", &connection, "lost".into()).unwrap();
        let new_worker = routes.register("b", &connection, "lost".into()).unwrap();
        let unsent = routes.register("c", &connection, "lost".into()).unwrap();
        routes.bind_worker(&old_worker, None, WorkerIncarnation::for_test(1));
        routes.bind_worker(&new_worker, None, WorkerIncarnation::for_test(2));
        let ended = routes.take_bound_to(None, WorkerIncarnation::for_test(1));
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].request_id, "a");
        assert!(routes.take(&new_worker).is_some());
        assert!(routes.take(&unsent).is_some());
    }
}
