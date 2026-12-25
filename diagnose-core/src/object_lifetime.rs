//! Strict structural recognition for `ObjectRef` in untyped JSON payloads.
use desk_agent_protocol::computer_use::ObjectRef;
use serde_json::Value;

/// Parse a serialized `ObjectRef` only when the JSON object carries the exact
/// three protocol keys (`token`, `snapshot_id`, `object_kind`).
pub(crate) fn parse_object_ref(value: &Value) -> Option<ObjectRef> {
    let map = value.as_object()?;
    if map.len() != 3
        || !map.contains_key("token")
        || !map.contains_key("snapshot_id")
        || !map.contains_key("object_kind")
    {
        return None;
    }
    serde_json::from_value(value.clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::ObjectKind;
    use serde_json::json;

    #[test]
    fn parses_exact_three_key_object_ref_and_rejects_extra_fields() {
        let valid = json!({
            "token": "object-1",
            "snapshot_id": "worker-1",
            "object_kind": "ui_element"
        });
        assert_eq!(
            parse_object_ref(&valid),
            Some(ObjectRef {
                token: "object-1".into(),
                snapshot_id: "worker-1".into(),
                object_kind: ObjectKind::UiElement,
            })
        );
        let with_legacy_expiry = json!({
            "token": "object-1",
            "snapshot_id": "worker-1",
            "object_kind": "ui_element",
            "expires_at": "2030-01-01T00:00:00Z"
        });
        assert!(parse_object_ref(&with_legacy_expiry).is_none());
        let with_extra = json!({
            "token": "object-1",
            "snapshot_id": "worker-1",
            "object_kind": "file",
            "name": "report.txt"
        });
        assert!(parse_object_ref(&with_extra).is_none());
        let missing_kind = json!({
            "token": "object-1",
            "snapshot_id": "worker-1"
        });
        assert!(parse_object_ref(&missing_kind).is_none());
    }
}
