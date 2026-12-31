//! Revocations outlive worker replacement. The daemon fences the queue, and
//! the worker fences requeued input plans and cancels active operations.
use desk_agent_protocol::desktop_assistance::{
    DesktopActionBinding, InterruptDesktopActionsPayload,
};
use desk_ipc_protocol::message::ServiceToWorker;
use std::collections::HashMap;

/// The immutable upstream namespace includes lane, endpoint and credential.
/// Never rewrite the signed plan or the scope used for Linux turn queries.
pub(crate) fn scoped(authority: &str, original: &DesktopActionBinding) -> DesktopActionBinding {
    DesktopActionBinding {
        conversation_id: format!("{authority}:{}", original.conversation_id),
        controller_connection_id: format!("{authority}:{}", original.controller_connection_id),
        ..original.clone()
    }
}

#[derive(Default)]
pub(crate) struct DesktopFence {
    conversations: HashMap<String, i64>,
    connections: HashMap<(String, String), i64>,
}

impl DesktopFence {
    pub(crate) fn apply(&mut self, interrupt: &InterruptDesktopActionsPayload) {
        let b = &interrupt.binding;
        let (entry, revision) = if interrupt.scope_only {
            (
                self.conversations
                    .entry(b.conversation_id.clone())
                    .or_insert(b.mode_revision),
                b.mode_revision,
            )
        } else {
            let key = (
                b.controller_connection_id.clone(),
                b.connection_epoch.clone(),
            );
            (
                self.connections.entry(key).or_insert(b.control_revision),
                b.control_revision,
            )
        };
        *entry = (*entry).max(revision);
    }

    pub(crate) fn revoked(&self, b: &DesktopActionBinding) -> bool {
        self.conversations
            .get(&b.conversation_id)
            .is_some_and(|max| b.mode_revision <= *max)
            || self
                .connections
                .get(&(
                    b.controller_connection_id.clone(),
                    b.connection_epoch.clone(),
                ))
                .is_some_and(|max| b.control_revision <= *max)
    }

    pub(crate) fn rejects(&self, msg: &ServiceToWorker) -> bool {
        let (authority, binding) = match msg {
            ServiceToWorker::ExecPlan(p) => {
                (p.desktop_authority.as_deref(), p.plan.desktop.as_ref())
            }
            ServiceToWorker::ExecPtyStart(p) => {
                (p.desktop_authority.as_deref(), p.plan.desktop.as_ref())
            }
            ServiceToWorker::ComputerActionPlan(p) => (
                p.turn_authority.as_deref(),
                p.plan.turn_scope.as_ref().and_then(|s| s.desktop.as_ref()),
            ),
            _ => return false,
        };
        binding.is_some_and(|b| authority.is_none_or(|a| self.revoked(&scoped(a, b))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_interrupt_isolated_by_authenticated_upstream() {
        let binding = DesktopActionBinding {
            controller_connection_id: "ctrl".into(),
            connection_epoch: "e".into(),
            conversation_id: "chat".into(),
            mode_revision: 0,
            control_revision: 0,
        };
        let authority = |lane| {
            crate::daemon::file_recovery_authority::bind(lane, "wss://host", "token").unwrap()
        };
        let local = scoped(&authority("local-signal"), &binding);
        for scope_only in [true, false] {
            let mut fence = DesktopFence::default();
            fence.apply(&InterruptDesktopActionsPayload {
                binding: local.clone(),
                scope_only,
            });
            assert!(fence.revoked(&local));
            assert!(!fence.revoked(&scoped(&authority("manager"), &binding)));
            assert!(!fence.revoked(&scoped(&authority("remote-signal"), &binding)));
        }
    }

    #[test]
    fn connection_and_conversation_cutoffs_are_independent_and_monotonic() {
        let a = DesktopActionBinding {
            controller_connection_id: "a".into(),
            connection_epoch: "1".into(),
            conversation_id: "chat".into(),
            mode_revision: 4,
            control_revision: 3,
        };
        let b = DesktopActionBinding {
            controller_connection_id: "b".into(),
            ..a.clone()
        };
        let mut fence = DesktopFence::default();
        let mut stop = InterruptDesktopActionsPayload {
            binding: a.clone(),
            scope_only: false,
        };
        fence.apply(&stop);
        stop.binding.control_revision = 1;
        fence.apply(&stop);
        assert!(fence.revoked(&a));
        assert!(!fence.revoked(&b));
        assert!(!fence.revoked(&DesktopActionBinding {
            connection_epoch: "2".into(),
            ..a.clone()
        }));
        assert!(!fence.revoked(&DesktopActionBinding {
            control_revision: 4,
            ..a.clone()
        }));
        stop.scope_only = true;
        fence.apply(&stop);
        assert!(fence.revoked(&b));
        assert!(!fence.revoked(&DesktopActionBinding {
            mode_revision: 5,
            ..b.clone()
        }));
        assert!(!fence.revoked(&DesktopActionBinding {
            conversation_id: "other".into(),
            ..b
        }));
        assert!(fence.revoked(&DesktopActionBinding {
            mode_revision: 5,
            ..a
        }));
    }
}
