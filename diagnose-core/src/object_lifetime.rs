//! Limits on the use of an already selected object. Readiness, evidence
//! retention, one-shot creation anchors and grants have separate deadlines.
use desk_agent_protocol::computer_use::ObjectRef;

/// Return a bound for comparing action deadlines only, never a retention time.
/// Live document placeholders and creation anchors require their own timed checks.
pub fn current_until(reference: &ObjectRef, now: u64) -> Option<u64> {
    let expiry =
        if reference.expires_at.is_empty() && reference.object_kind.permits_untimed_reference() {
            u64::MAX
        } else {
            let date = desk_utils::datetime::parse_rfc3339(&reference.expires_at).ok()?;
            u64::try_from(desk_utils::datetime::unix_millis(date)).ok()?
        };
    (expiry > now).then_some(expiry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::ObjectKind;

    #[test]
    fn only_concrete_observations_can_omit_a_deadline() {
        let mut reference = ObjectRef {
            token: "object".into(),
            snapshot_id: "version".into(),
            object_kind: ObjectKind::File,
            expires_at: String::new(),
        };
        for kind in [
            ObjectKind::File,
            ObjectKind::BrowserSurface,
            ObjectKind::Range,
            ObjectKind::Worksheet,
            ObjectKind::Slide,
            ObjectKind::Document,
        ] {
            reference.object_kind = kind;
            assert_eq!(current_until(&reference, 86_400_001), Some(u64::MAX));
        }
        reference.object_kind = ObjectKind::TerminalOutput;
        assert_eq!(current_until(&reference, 1), None);
        reference.object_kind = ObjectKind::File;
        reference.expires_at = "bad".into();
        assert_eq!(current_until(&reference, 1), None);
        reference.expires_at = "1970-01-01T00:05:00Z".into();
        assert_eq!(current_until(&reference, 299_999), Some(300_000));
        assert_eq!(current_until(&reference, 300_000), None);
    }
}
