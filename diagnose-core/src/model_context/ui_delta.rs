//! Pair only consecutive comparable, accepted desktop observations. Edits
//! always compare the two fully projected trees, never previously emitted diffs.
use super::{
    ModelContextView,
    tool_history::{Delivery, Replay, eligible, name},
};
use crate::{chat::ChatMessage, seam::ModelRequest, ui_references::UiReferenceState};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

fn scope(m: &ChatMessage, args: &str) -> Option<Value> {
    if !eligible(m)
        || m.tool_status != Some(desk_agent_protocol::agent_event::ToolStatus::Completed)
    {
        return None;
    }
    let mut selection = serde_json::from_str::<Value>(args).ok()?;
    let obj = selection.as_object_mut()?;
    if !["root", "root_id", "window_id"]
        .iter()
        .any(|k| obj.get(*k).is_some_and(|v| !v.is_null()))
        || ["focused_only", "element_only", "overview"]
            .iter()
            .any(|k| obj.get(*k) == Some(&Value::Bool(true)))
    {
        return None;
    }
    if obj.contains_key("query") {
        obj.entry("regex").or_insert(json!(true));
        obj.entry("case_sensitive").or_insert(json!(false));
    }
    let mut value = serde_json::from_str::<Value>(&m.text).ok()?;
    crate::ui_model_output::expand_references(&mut value);
    let body = value.pointer("/ReadContext/DesktopUiInspect")?;
    if body["truncated"] != false || !body["wait"].is_null() {
        return None;
    }
    let nodes = body["nodes"].as_array()?;
    let first = nodes.first()?;
    let desktop = first["object_ref"]["snapshot_id"].as_str()?;
    let application = body["application_token"].as_str()?;
    let adapter = body["adapter"].as_object()?;
    let device = m
        .data_envelope
        .as_ref()?
        .provenance
        .source_object_id
        .as_deref()?
        .strip_suffix(m.tool_call_id.as_deref()?)?
        .strip_suffix(':')?;
    let mut ids = HashSet::new();
    for (i, n) in nodes.iter().enumerate() {
        let id = n["element_id"].as_str()?;
        if id.is_empty()
            || !ids.insert(id)
            || n["object_ref"]["snapshot_id"] != desktop
            || n["collapsed_children"].as_u64().unwrap_or(0) != 0
            || (!n["parent_index"].is_null() && n["parent_index"].as_u64()? >= i as u64)
        {
            return None;
        }
    }
    Some(json!([device, desktop, adapter, application, selection]))
}

pub(crate) fn select(view: &mut ModelContextView, template: &ModelRequest) {
    let mut previous = None;
    for m in &view.messages {
        if name(m) != Some("inspect_desktop_ui") {
            continue;
        }
        let pred = previous.take();
        let Some(loc) = template
            .result_locators
            .iter()
            .find(|l| l.message_id == m.message_id)
        else {
            continue;
        };
        let Some(args) = view
            .messages
            .iter()
            .flat_map(|m| &m.tool_calls)
            .find(|c| c.id == loc.call_id)
        else {
            continue;
        };
        let Some(key) = scope(m, &args.arguments_json) else {
            continue;
        };
        if let Some(d) = view.tools.active.get(&m.message_id) {
            if matches!(d.replay, Replay::Observation | Replay::Changes(_)) {
                previous = Some((key, m.message_id.clone()));
            }
        } else if view.tools.active.len() < 512 {
            let replay = match pred {
                Some((scope, id)) if scope == key => Replay::Changes(id),
                _ => Replay::Observation,
            };
            view.tools.active.insert(
                m.message_id.clone(),
                Delivery {
                    replay,
                    lines: vec![],
                },
            );
        }
    }
}

fn by_id(nodes: &[Value]) -> Option<BTreeMap<&str, &Value>> {
    let mut index = BTreeMap::new();
    for node in nodes {
        let id = node["element_id"].as_str()?;
        if !id.starts_with('e')
            || id.len() < 2
            || !id[1..].bytes().all(|b| b.is_ascii_digit())
            || index.insert(id, node).is_some()
        {
            return None;
        }
    }
    Some(index)
}

fn difference(before: &[Value], after: &[Value], base: &str) -> Option<Value> {
    let old = by_id(before)?;
    let current = by_id(after)?;
    let mut upsert = vec![];
    for node in after {
        let id = node["element_id"].as_str()?;
        if old.get(id) != Some(&node) {
            upsert.push(node);
        }
    }
    let removed = old
        .keys()
        .filter(|k| !current.contains_key(*k))
        .collect::<Vec<_>>();
    let mut delta = json!({"base_message_id":base,"replace_or_add":upsert,"removed":removed,"node_count":after.len()});
    if before
        .iter()
        .map(|n| &n["element_id"])
        .ne(after.iter().map(|n| &n["element_id"]))
    {
        delta["order"] = Value::Array(after.iter().map(|n| n["element_id"].clone()).collect());
    }
    Some(delta)
}

#[derive(Default)]
pub(crate) struct Visible {
    previous: Option<(String, Vec<Value>)>,
}

impl Visible {
    pub(crate) fn project(
        &mut self,
        m: &mut ChatMessage,
        mode: &Replay,
        refs: &UiReferenceState,
    ) -> Option<()> {
        if !matches!(mode, Replay::Changes(_) | Replay::Observation) {
            return None;
        }
        let alias = refs.message_alias(&m.message_id)?;
        let mut full = serde_json::from_str::<Value>(&m.text).ok()?;
        let path = "/ReadContext/DesktopUiInspect";
        full.pointer_mut(path)?["observation_message_id"] = alias.into();
        let nodes = full.pointer(path)?["nodes"].as_array()?;
        let previous = self.previous.replace((m.message_id.clone(), nodes.clone()));
        let mut output = full.to_string();
        if let Replay::Changes(base) = mode
            && let Some((id, before)) = previous
            && id == *base
            && let Some(alias) = refs.message_alias(base)
            && let Some(delta) = difference(&before, nodes, alias)
        {
            let body = full.pointer_mut(path)?.as_object_mut()?;
            body.remove("nodes");
            body.insert("changes".into(), delta);
            let short = full.to_string();
            let cost = |s: &str| json!(s).to_string().len();
            if cost(&short) * 10 <= cost(&output) * 7 {
                output = short;
            }
        }
        m.replace_identifiers(output);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn node_replacement_preserves_false_null_order_and_removal() {
        let initial = [
            json!({"element_id":"e1","enabled":false,"value":"old"}),
            json!({"element_id":"e2"}),
        ];
        let next = [
            json!({"element_id":"e3","enabled":null}),
            json!({"element_id":"e1","parent_index":0,"is_protected":true}),
        ];
        let patch = difference(&initial, &next, "msg1").unwrap();
        assert_eq!(patch["removed"], json!(["e2"]));
        assert_eq!(patch["order"], json!(["e3", "e1"]));
        assert_eq!(patch["replace_or_add"], json!(next));
        assert!(!patch.to_string().contains("old"));
        assert_eq!(
            difference(&next, &next, "msg2").unwrap()["replace_or_add"],
            json!([])
        );
        assert!(difference(&initial, &[next[0].clone(), next[0].clone()], "msg1").is_none());
    }

    #[test]
    fn consecutive_observations_rebuild_after_a_missing_base() {
        let mut refs = UiReferenceState::default();
        refs.register_message_ids(["one", "two", "three", "four"])
            .unwrap();
        let mut visible = Visible::default();
        let mut view = |id: &str, mode: Replay, n: usize| {
            let mut nodes=(0..50).map(|i|json!({"element_id":format!("e{i}"),"name":format!("control {i}"),"role":"button"})).collect::<Vec<_>>();
            nodes[n]["enabled"] = json!(false);
            let mut message=ChatMessage::tool_result(id,id,json!({"ReadContext":{"DesktopUiInspect":{"node_defaults":{"enabled":true},"nodes":nodes}}}).to_string());
            visible.project(&mut message, &mode, &refs).unwrap();
            let result: Value = serde_json::from_str(&message.text).unwrap();
            result["ReadContext"]["DesktopUiInspect"].clone()
        };
        let one = view("one", Replay::Observation, 1);
        let two = view("two", Replay::Changes("one".into()), 2);
        let three = view("three", Replay::Changes("two".into()), 3);
        assert_eq!(one["nodes"].as_array().unwrap().len(), 50);
        assert_eq!(
            two["changes"]["base_message_id"],
            one["observation_message_id"]
        );
        assert_eq!(
            three["changes"]["base_message_id"],
            two["observation_message_id"]
        );
        let changed = &three["changes"]["replace_or_add"];
        assert_eq!(changed[0]["element_id"], "e2");
        assert!(changed[0].get("enabled").is_none());
        assert_eq!(changed[1]["enabled"], false);
        assert_eq!(changed.as_array().unwrap().len(), 2);
        assert!(view("four", Replay::Changes("missing".into()), 1)["nodes"].is_array());
    }

    #[test]
    fn projected_desktop_delta_uses_registered_element_aliases_after_redaction() {
        let mut messages = Vec::new();
        for (id, selected) in [("obs1", 3), ("obs2", 7)] {
            let nodes = (0..40).map(|i| {
                let token = format!("native-opaque-{i}");
                json!({"object_ref":{"object_kind":"ui_element","token":token,"snapshot_id":"generation","expires_at":""},
                    "element_id":token,"name":format!("Button {i}"),"role":"button",
                    "enabled":i!=selected,"is_protected":true,"value":"protected-field"})
            }).collect::<Vec<_>>();
            let mut batch = crate::result_model_ids::tests::evidence(
                "inspect_desktop_ui",
                id,
                json!({"root_id":"w1"}),
                json!({"ReadContext":{"DesktopUiInspect":{
                    "application_token":"owner","adapter":{"kind":"macos_accessibility","version":"1"},
                    "snapshot_id":id, "truncated":false,"nodes":nodes
                }}}),
            );
            let result = batch.last_mut().unwrap();
            result.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);
            result
                .data_envelope
                .as_mut()
                .unwrap()
                .provenance
                .source_object_id = Some(format!("device:{id}"));
            result.message_id = id.to_owned();
            let mut proposal = batch[batch.len() - 2].clone();
            proposal.message_id = format!("call-{id}");
            messages.push(proposal);
            messages.push(batch.pop().unwrap());
        }
        let mut refs = UiReferenceState::default();
        refs.observe(&messages).unwrap();
        refs.register_message_ids(["obs1", "obs2"]).unwrap();
        let mut request =
            ModelRequest::text_only(messages, crate::prompt::ResponseFormatSpec::None);
        request.use_case = crate::model_profile::ModelUseCase::Agent;
        request.ui_references = Some(refs);
        request.result_locators = crate::result_model_ids::locators(&request.messages);
        for loc in &mut request.result_locators {
            loc.replay = if loc.message_id == "obs1" {
                Replay::Observation
            } else {
                Replay::Changes("obs1".into())
            };
        }
        let shown = crate::ui_model_ids::project_request(&request);
        let body = &shown.messages.last().unwrap().text;
        assert!(!body.contains("native-opaque-"));
        assert!(!body.contains("protected-field"));
        let data: Value = serde_json::from_str(body).unwrap();
        let changes = &data["ReadContext"]["DesktopUiInspect"]["changes"];
        assert_eq!(
            changes["replace_or_add"].as_array().map(Vec::len),
            Some(2),
            "{:.350}",
            body
        );
        assert_eq!(changes["base_message_id"], "msg1");
        assert!(
            request
                .messages
                .last()
                .unwrap()
                .text
                .contains("protected-field")
        );
    }

    #[test]
    fn scope_compares_effective_filters_device_and_native_identity() {
        let mut msg=crate::result_model_ids::tests::evidence("inspect_desktop_ui","q",json!({"root_id":"w1"}),json!({"ReadContext":{"DesktopUiInspect":{
            "application_token":"owner", "adapter":{"kind":"macos_accessibility","version":"1"},"truncated":false,
            "nodes":[{"object_ref":{"object_kind":"ui_element","token":"control","snapshot_id":"desktop","expires_at":"2099-01-01T00:00:00Z"},"element_id":"control","name":"Save","role":"button"}]
        }}})).pop().unwrap();
        msg.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);
        msg.data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_object_id = Some("device:q".into());
        let args = json!({"root_id":"w1","query":"Save|保存"}).to_string();
        let key = scope(&msg, &args).unwrap();
        assert_eq!(
            scope(
                &msg,
                &json!({"root_id":"w1","query":"Save|保存","regex":true,"case_sensitive":false})
                    .to_string()
            ),
            Some(key.clone())
        );
        for other in [
            json!({"root_id":"w2","query":"Save|保存"}),
            json!({"root_id":"w1","query":"Save|保存","regex":false}),
            json!({"root_id":"w1","query":"保存|Save"}),
        ] {
            assert_ne!(scope(&msg, &other.to_string()), Some(key.clone()));
        }
        assert!(scope(&msg, r#"{"query":"Save"}"#).is_none());
        msg.text = msg
            .text
            .replace("\"truncated\":false", "\"truncated\":true");
        assert!(scope(&msg, &args).is_none());
    }
}
