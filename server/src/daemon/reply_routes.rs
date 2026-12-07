//! Requester-bound worker dispatches and the upstream connections that own their replies.

use std::collections::HashMap;
use std::sync::Mutex;

use desk_ipc_protocol::message::WorkerKey;
use desk_signal_facade::model::signal::SignalingType;
use tokio::sync::mpsc::UnboundedSender;

use crate::daemon::worker_manager::WorkerIncarnation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedReply {
    pub(crate) terminal: SignalingType,
    pub(crate) interim: Option<SignalingType>,
}

impl ExpectedReply {
    pub(crate) const fn single(terminal: SignalingType) -> Self {
        Self {
            terminal,
            interim: None,
        }
    }

    fn admits(self, kind: SignalingType, error: bool) -> bool {
        self.terminal == kind || (!error && self.interim == Some(kind))
    }
}

#[derive(Clone)]
pub struct Route {
    expected: ExpectedReply,
    /// The id the central asked under, restored on the way out.
    pub request_id: String,
    pub connection: UnboundedSender<String>,
    /// The frame owed to the requester when the worker leaves without answering.
    pub worker_lost: String,
    worker: Option<(Option<WorkerKey>, WorkerIncarnation)>,
}

impl Route {
    fn bound_to(&self, key: Option<&WorkerKey>, incarnation: WorkerIncarnation) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|(k, i)| k.as_ref() == key && *i == incarnation)
    }

    fn is_action(&self) -> bool {
        self.expected.terminal == SignalingType::ComputerActionCompleted
    }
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
        terminal: SignalingType,
        worker_lost: String,
    ) -> Result<String, Duplicate> {
        let mut pending = self.lock();
        pending.retain(|_, route| route.is_action() || !route.connection.is_closed());
        if let Some(route) = pending
            .values()
            .find(|route| !route.is_action() && route.request_id == request_id)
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
                expected: ExpectedReply::single(terminal),
                request_id: request_id.to_string(),
                connection: connection.clone(),
                worker_lost,
                worker: None,
            },
        );
        Ok(dispatch_id)
    }

    /// Hold the generation through a disconnect until the action finishes.
    pub fn occupy(
        &self,
        generation: &str,
        connection: &UnboundedSender<String>,
        worker_lost: String,
    ) -> bool {
        use std::collections::hash_map::Entry;
        let mut pending = self.lock();
        let Entry::Vacant(entry) = pending.entry(generation.to_owned()) else {
            return false;
        };
        entry.insert(Route {
            request_id: generation.to_owned(),
            expected: ExpectedReply {
                terminal: SignalingType::ComputerActionCompleted,
                interim: Some(SignalingType::ComputerActionStarted),
            },
            connection: connection.clone(),
            worker_lost,
            worker: None,
        });
        true
    }

    pub fn awaiting_on(
        &self,
        request_id: &str,
        terminal: SignalingType,
        connection: &UnboundedSender<String>,
    ) -> bool {
        self.lock().values().any(|route| {
            route.request_id == request_id
                && route.expected.terminal == terminal
                && route.connection.same_channel(connection)
        })
    }

    pub fn action_worker(
        &self,
        generation: &str,
    ) -> Option<(Option<WorkerKey>, WorkerIncarnation)> {
        self.lock()
            .get(generation)
            .filter(|r| r.is_action())
            .and_then(|r| r.worker.clone())
    }

    /// Select and, for a terminal reply, consume the same dispatch under one lock.
    pub(crate) fn for_worker_reply(
        &self,
        id: &str,
        kind: SignalingType,
        error: bool,
        key: Option<&WorkerKey>,
        incarnation: WorkerIncarnation,
    ) -> Option<Route> {
        let mut pending = self.lock();
        let route = pending.get(id)?;
        if !route.bound_to(key, incarnation) {
            return None;
        }
        Self::consume_reply(&mut pending, id, kind, error)
    }

    fn consume_reply(
        pending: &mut HashMap<String, Route>,
        id: &str,
        kind: SignalingType,
        error: bool,
    ) -> Option<Route> {
        let route = pending.get(id)?;
        if route.expected.terminal == kind {
            pending.remove(id)
        } else if route.expected.admits(kind, error) {
            Some(route.clone())
        } else {
            None
        }
    }

    #[cfg(test)]
    pub fn for_reply(&self, id: &str, kind: SignalingType, error: bool) -> Option<Route> {
        Self::consume_reply(&mut self.lock(), id, kind, error)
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
    #[cfg(test)]
    pub fn is_bound_to(
        &self,
        dispatch_id: &str,
        key: Option<&WorkerKey>,
        incarnation: WorkerIncarnation,
        kind: SignalingType,
        error: bool,
    ) -> bool {
        self.lock().get(dispatch_id).is_some_and(|route| {
            route.expected.admits(kind, error) && route.bound_to(key, incarnation)
        })
    }

    /// The route of `dispatch_id`; it is consumed.
    pub fn take(&self, dispatch_id: &str) -> Option<Route> {
        self.lock().remove(dispatch_id)
    }

    /// End the dispatches the given worker instance never answered, sending
    /// each requester whose connection is still up its recorded failure.
    pub fn end_worker(&self, key: Option<&WorkerKey>, incarnation: WorkerIncarnation) {
        let routes: Vec<_> = self
            .lock()
            .extract_if(|_, route| route.bound_to(key, incarnation))
            .map(|(_, route)| route)
            .collect();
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
        let dispatch = routes
            .register(
                "r1",
                &first,
                SignalingType::FileRecoveryManaged,
                "lost".into(),
            )
            .unwrap();
        assert_ne!(dispatch, "r1");
        assert_eq!(
            routes.register(
                "r1",
                &second,
                SignalingType::FileRecoveryManaged,
                "lost".into()
            ),
            Err(Duplicate::OtherConnection)
        );
        assert_eq!(
            routes.register(
                "r1",
                &first,
                SignalingType::FileRecoveryManaged,
                "lost".into()
            ),
            Err(Duplicate::SameConnection)
        );
        let route = routes.take(&dispatch).unwrap();
        assert_eq!(route.request_id, "r1");
        assert!(route.connection.same_channel(&first));
        assert!(routes.take(&dispatch).is_none());
        assert!(
            routes
                .register(
                    "r1",
                    &second,
                    SignalingType::FileRecoveryManaged,
                    "lost".into()
                )
                .is_ok()
        );
    }

    #[test]
    fn a_reused_id_after_a_disconnect_gets_a_new_dispatch() {
        let routes = ReplyRoutes::default();
        let (ended, ended_rx) = unbounded_channel();
        let (live, _live_rx) = unbounded_channel();
        let old = routes
            .register(
                "r1",
                &ended,
                SignalingType::FileRecoveryManaged,
                "lost".into(),
            )
            .unwrap();
        drop(ended_rx);
        let new = routes
            .register(
                "r1",
                &live,
                SignalingType::FileRecoveryManaged,
                "lost".into(),
            )
            .unwrap();
        assert_ne!(old, new);
        assert!(routes.take(&old).is_none());
        assert!(routes.take(&new).unwrap().connection.same_channel(&live));
    }

    #[test]
    fn only_the_departed_worker_instance_ends_its_routes() {
        let routes = ReplyRoutes::default();
        let (connection, mut rx) = unbounded_channel();
        let old_worker = routes
            .register(
                "a",
                &connection,
                SignalingType::FileRecoveryManaged,
                "lost-a".into(),
            )
            .unwrap();
        let new_worker = routes
            .register(
                "b",
                &connection,
                SignalingType::FileRecoveryManaged,
                "lost-b".into(),
            )
            .unwrap();
        let unsent = routes
            .register(
                "c",
                &connection,
                SignalingType::FileRecoveryManaged,
                "lost-c".into(),
            )
            .unwrap();
        routes.bind_worker(&old_worker, None, WorkerIncarnation::for_test(1));
        routes.bind_worker(&new_worker, None, WorkerIncarnation::for_test(2));
        routes.end_worker(None, WorkerIncarnation::for_test(1));
        assert_eq!(rx.try_recv().unwrap(), "lost-a");
        assert!(rx.try_recv().is_err());
        routes.end_worker(None, WorkerIncarnation::for_test(2));
        assert_eq!(rx.try_recv().unwrap(), "lost-b");
        assert!(rx.try_recv().is_err());
        assert!(routes.take(&unsent).is_some());
    }

    #[test]
    fn only_the_bound_resident_instance_may_answer() {
        let routes = ReplyRoutes::default();
        let (connection, _rx) = unbounded_channel();
        let dispatch = routes
            .register(
                "a",
                &connection,
                SignalingType::FileRecoveryManaged,
                "lost".into(),
            )
            .unwrap();
        let key = WorkerKey {
            session: desk_ipc_protocol::message::SessionKey {
                platform_session_id: "s".into(),
                session_generation: 1,
            },
            desktop: desk_ipc_protocol::message::DesktopTarget::LinuxSession,
        };
        assert!(!routes.is_bound_to(
            &dispatch,
            Some(&key),
            WorkerIncarnation::for_test(1),
            SignalingType::FileRecoveryManaged,
            false
        ));
        routes.bind_worker(&dispatch, Some(&key), WorkerIncarnation::for_test(1));
        assert!(routes.is_bound_to(
            &dispatch,
            Some(&key),
            WorkerIncarnation::for_test(1),
            SignalingType::FileRecoveryManaged,
            false
        ));
        assert!(!routes.is_bound_to(
            &dispatch,
            Some(&key),
            WorkerIncarnation::for_test(2),
            SignalingType::FileRecoveryManaged,
            false
        ));
    }
}
