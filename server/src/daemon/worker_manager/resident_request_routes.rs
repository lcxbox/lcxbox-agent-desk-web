//! Correlates physical display restores with the resident worker that received them.
use super::{ServiceToWorker, WorkerIncarnation, WorkerKey};
use desk_signal_facade::model::signal::SignalingType;
use std::collections::HashMap;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use tokio::time::Instant;

/// An abandoned display restore is forgotten after this deadline.
const ROUTE_TTL: Duration = Duration::from_secs(600);
/// Bound on remembered routes. A full table evicts its oldest route rather than
/// refusing new requests.
const MAX_ROUTES: usize = 1024;

struct Route {
    key: WorkerKey,
    incarnation: WorkerIncarnation,
    expected: ExpectedReply,
    deadline: Instant,
}

pub(crate) use crate::daemon::reply_routes::ExpectedReply;

#[derive(Default)]
pub(crate) struct ResidentRequestRoutes {
    routes: StdMutex<HashMap<String, Route>>,
}

/// The request id and expected replies of a central request that carries no
/// browser connection. Requests with a connection are admitted by that
/// connection's session binding instead.
pub(super) fn central_reply_route(message: &ServiceToWorker) -> Option<(&str, ExpectedReply)> {
    match message {
        // The last browser may belong to a different worker than the display restore.
        ServiceToWorker::SetPhysicalDisplayMode(payload) if payload.connection_id.is_empty() => {
            Some((
                payload.request_id.as_str(),
                ExpectedReply::single(SignalingType::DisplaySettingsChanged),
            ))
        }
        _ => None,
    }
}

impl ResidentRequestRoutes {
    pub(super) fn record(
        &self,
        request_id: &str,
        key: WorkerKey,
        incarnation: WorkerIncarnation,
        expected: ExpectedReply,
    ) {
        self.record_at(request_id, key, incarnation, expected, Instant::now());
    }

    fn record_at(
        &self,
        request_id: &str,
        key: WorkerKey,
        incarnation: WorkerIncarnation,
        expected: ExpectedReply,
        now: Instant,
    ) {
        let mut routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        routes.retain(|_, route| route.deadline > now);
        if routes.len() >= MAX_ROUTES
            && !routes.contains_key(request_id)
            && let Some(oldest) = routes
                .iter()
                .min_by_key(|(_, route)| route.deadline)
                .map(|(id, _)| id.clone())
        {
            routes.remove(&oldest);
        }
        // The central issues request ids; a repeated id follows its latest send.
        routes.insert(
            request_id.to_owned(),
            Route {
                key,
                incarnation,
                expected,
                deadline: now + ROUTE_TTL,
            },
        );
    }

    /// Undo a route whose request could not be sent.
    pub(super) fn forget(&self, request_id: &str) {
        self.routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(request_id);
    }

    /// Admit a reply of `reply` type when it comes from the worker the request
    /// went to. The final reply consumes the route, so a request is finished
    /// once; an interim reply leaves it in place.
    pub(crate) fn admit_reply(
        &self,
        request_id: &str,
        key: &WorkerKey,
        incarnation: WorkerIncarnation,
        reply: SignalingType,
    ) -> bool {
        let mut routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        let Some(route) = routes.get(request_id).filter(|route| {
            route.key == *key && route.incarnation == incarnation && route.deadline > Instant::now()
        }) else {
            return false;
        };
        if route.expected.terminal == reply {
            routes.remove(request_id);
            true
        } else {
            route.expected.interim == Some(reply)
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.routes.lock().unwrap().len()
    }
}

#[cfg(test)]
pub(crate) fn record_for_test(
    routes: &ResidentRequestRoutes,
    request_id: &str,
    key: WorkerKey,
    incarnation: WorkerIncarnation,
    expected: ExpectedReply,
) {
    routes.record(request_id, key, incarnation, expected);
}

#[cfg(test)]
impl ExpectedReply {
    pub(crate) const fn single_for_test(terminal: SignalingType) -> Self {
        Self::single(terminal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_ipc_protocol::message::{DesktopTarget, SessionKey};

    fn key(session: &str) -> WorkerKey {
        WorkerKey {
            session: SessionKey {
                platform_session_id: session.into(),
                session_generation: 1,
            },
            desktop: DesktopTarget::LinuxSession,
        }
    }

    #[test]
    fn only_the_dispatched_worker_answers_once_with_the_expected_type() {
        let routes = ResidentRequestRoutes::default();
        let incarnation = WorkerIncarnation(7);
        routes.record(
            "r1",
            key("a"),
            incarnation,
            ExpectedReply::single(SignalingType::FileRecoveryManaged),
        );
        // Another session, a replaced worker or another reply type is refused.
        assert!(!routes.admit_reply(
            "r1",
            &key("b"),
            incarnation,
            SignalingType::FileRecoveryManaged
        ));
        assert!(!routes.admit_reply(
            "r1",
            &key("a"),
            WorkerIncarnation(8),
            SignalingType::FileRecoveryManaged
        ));
        assert!(!routes.admit_reply(
            "r1",
            &key("a"),
            incarnation,
            SignalingType::TerminalCommandsListed
        ));
        assert!(routes.admit_reply(
            "r1",
            &key("a"),
            incarnation,
            SignalingType::FileRecoveryManaged
        ));
        // The route is consumed by its reply.
        assert!(!routes.admit_reply(
            "r1",
            &key("a"),
            incarnation,
            SignalingType::FileRecoveryManaged
        ));
        assert!(!routes.admit_reply(
            "unknown",
            &key("a"),
            incarnation,
            SignalingType::FileRecoveryManaged
        ));
    }

    #[test]
    fn forgotten_and_expired_routes_admit_nothing() {
        let routes = ResidentRequestRoutes::default();
        let incarnation = WorkerIncarnation(1);
        routes.record(
            "sent",
            key("a"),
            incarnation,
            ExpectedReply::single(SignalingType::FileRecoveryManaged),
        );
        routes.forget("sent");
        assert!(!routes.admit_reply(
            "sent",
            &key("a"),
            incarnation,
            SignalingType::FileRecoveryManaged
        ));

        let past = Instant::now() - ROUTE_TTL - Duration::from_secs(1);
        routes.record_at(
            "old",
            key("a"),
            incarnation,
            ExpectedReply::single(SignalingType::FileRecoveryManaged),
            past,
        );
        assert!(!routes.admit_reply(
            "old",
            &key("a"),
            incarnation,
            SignalingType::FileRecoveryManaged
        ));
        // Recording again prunes expired routes.
        routes.record(
            "new",
            key("a"),
            incarnation,
            ExpectedReply::single(SignalingType::FileRecoveryManaged),
        );
        assert_eq!(routes.len(), 1);
    }

    #[test]
    fn a_full_table_evicts_its_oldest_route_instead_of_refusing() {
        let routes = ResidentRequestRoutes::default();
        let incarnation = WorkerIncarnation(1);
        let start = Instant::now();
        for index in 0..MAX_ROUTES {
            routes.record_at(
                &format!("r{index}"),
                key("a"),
                incarnation,
                ExpectedReply::single(SignalingType::TerminalCommandsListed),
                start + Duration::from_millis(index as u64),
            );
        }
        routes.record(
            "latest",
            key("a"),
            incarnation,
            ExpectedReply::single(SignalingType::TerminalCommandsListed),
        );
        assert_eq!(routes.len(), MAX_ROUTES);
        assert!(!routes.admit_reply(
            "r0",
            &key("a"),
            incarnation,
            SignalingType::TerminalCommandsListed
        ));
        assert!(routes.admit_reply(
            "r1",
            &key("a"),
            incarnation,
            SignalingType::TerminalCommandsListed
        ));
        assert!(routes.admit_reply(
            "latest",
            &key("a"),
            incarnation,
            SignalingType::TerminalCommandsListed
        ));
    }

    #[test]
    fn only_a_connection_less_physical_mode_request_needs_a_route() {
        use desk_ipc_protocol::message::{PhysicalDisplayAction, SetPhysicalDisplayModePayload};
        let request = |connection_id: &str| {
            ServiceToWorker::SetPhysicalDisplayMode(SetPhysicalDisplayModePayload {
                request_id: "p1".into(),
                connection_id: connection_id.into(),
                connection_epoch: "epoch".into(),
                device_name: "display".into(),
                capture_backend: String::new(),
                operation_id: 1,
                action: PhysicalDisplayAction::Select {
                    selector: "mode".into(),
                },
            })
        };
        assert_eq!(
            central_reply_route(&request("")),
            Some((
                "p1",
                ExpectedReply::single(SignalingType::DisplaySettingsChanged)
            ))
        );
        assert_eq!(central_reply_route(&request("conn")), None);
    }
}
