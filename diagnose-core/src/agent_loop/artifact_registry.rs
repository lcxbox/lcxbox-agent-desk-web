//! Metadata checks for reusing verified artifacts; this does not grant access.
use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};

pub(super) fn live_reference(file: &ObjectRef, _now: u64) -> bool {
    file.object_kind == ObjectKind::File && !file.token.is_empty() && !file.snapshot_id.is_empty()
}
