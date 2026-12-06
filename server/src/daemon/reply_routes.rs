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

/// Why a request id could not be routed: a live connection already waits on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Duplicate {
    /// The same connection sent the id again; its first request still answers.
    SameConnection,
    /// Another connection holds the id.
    OtherConnection,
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
    ) -> Result<String, Duplicate> {
        let mut pending = self.lock();
        pending.retain(|_, route| !route.connection.is_closed());
        if let Some(route) = pending
            .values()
            .find(|route| route.request_id == request_id)
        {
            return Err(if route.connection.same_channel(connection) {
                Duplicate::SameConnection
            } else {
                Duplicate::OtherConnection
            });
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
        Ok(dispatch_id)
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

    /// Whether `dispatch_id` is pending on exactly this worker instance, the
    /// only one whose reply to it is admitted.
    pub fn is_bound_to(
        &self,
        dispatch_id: &str,
        key: &WorkerKey,
        incarnation: WorkerIncarnation,
    ) -> bool {
        self.lock().get(dispatch_id).is_some_and(|route| {
            route
                .worker
                .as_ref()
                .is_some_and(|(k, i)| k.as_ref() == Some(key) && *i == incarnation)
        })
    }

    /// The route of `dispatch_id`; it is consumed.
    pub fn take(&self, dispatch_id: &str) -> Option<Route> {
        self.lock().remove(dispatch_id)
    }

    /// End the dispatches the given worker instance never answered, sending
    /// each requester whose connection is still up its recorded failure.
    pub fn end_worker(&self, key: Option<&WorkerKey>, incarnation: WorkerIncarnation) {
        self.end_where(|k, i| k == key && i == incarnation);
    }

    /// End every dispatch handed to a worker, for when all workers are removed.
    pub fn end_all_workers(&self) {
        self.end_where(|_, _| true);
    }

    fn end_where(&self, ended: impl Fn(Option<&WorkerKey>, WorkerIncarnation) -> bool) {
        let routes: Vec<Route> = {
            let mut pending = self.lock();
            let ids: Vec<String> = pending
                .iter()
                .filter(|(_, route)| {
                    route
                        .worker
                        .as_ref()
                        .is_some_and(|(k, i)| ended(k.as_ref(), *i))
                })
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| pending.remove(id)).collect()
        };
        for route in routes {
            let _ = route.connection.send(route.worker_lost);
        }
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
        assert_eq!(
            routes.register("r1", &second, "lost".into()),
            Err(Duplicate::OtherConnection)
        );
        assert_eq!(
            routes.register("r1", &first, "lost".into()),
            Err(Duplicate::SameConnection)
        );
        let route = routes.take(&dispatch).unwrap();
        assert_eq!(route.request_id, "r1");
        assert!(route.connection.same_channel(&first));
        assert!(routes.take(&dispatch).is_none());
        assert!(routes.register("r1", &second, "lost".into()).is_ok());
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
        let (connection, mut rx) = unbounded_channel();
        let old_worker = routes.register("a", &connection, "lost-a".into()).unwrap();
        let new_worker = routes.register("b", &connection, "lost-b".into()).unwrap();
        let unsent = routes.register("c", &connection, "lost-c".into()).unwrap();
        routes.bind_worker(&old_worker, None, WorkerIncarnation::for_test(1));
        routes.bind_worker(&new_worker, None, WorkerIncarnation::for_test(2));
        routes.end_worker(None, WorkerIncarnation::for_test(1));
        assert_eq!(rx.try_recv().unwrap(), "lost-a");
        assert!(rx.try_recv().is_err());
        routes.end_all_workers();
        assert_eq!(rx.try_recv().unwrap(), "lost-b");
        assert!(rx.try_recv().is_err());
        assert!(routes.take(&unsent).is_some());
    }

    #[test]
    fn only_the_bound_resident_instance_may_answer() {
        let routes = ReplyRoutes::default();
        let (connection, _rx) = unbounded_channel();
        let dispatch = routes.register("a", &connection, "lost".into()).unwrap();
        let key = WorkerKey {
            session: desk_ipc_protocol::message::SessionKey {
                platform_session_id: "s".into(),
                session_generation: 1,
            },
            desktop: desk_ipc_protocol::message::DesktopTarget::LinuxSession,
        };
        assert!(!routes.is_bound_to(&dispatch, &key, WorkerIncarnation::for_test(1)));
        routes.bind_worker(&dispatch, Some(&key), WorkerIncarnation::for_test(1));
        assert!(routes.is_bound_to(&dispatch, &key, WorkerIncarnation::for_test(1)));
        assert!(!routes.is_bound_to(&dispatch, &key, WorkerIncarnation::for_test(2)));
    }
}
