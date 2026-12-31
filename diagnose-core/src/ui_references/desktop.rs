//! Keep action facts beside retained aliases. Original message order also orders late attachments.
use super::*;
use desk_agent_protocol::computer_use::{ComputerActionKind, UiEnabledState, UiSemanticActionKind};

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Desktop {
    next: u64,
    positions: BTreeMap<String, u64>,
    /// Highest `position` belonging to a message retired to cold storage.
    /// Any late replay/re-observation at or below this watermark is ignored.
    #[serde(default)]
    retired_position_watermark: u64,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) withheld: BTreeSet<String>,
    facts: BTreeMap<String, Fact>,
    identities: BTreeMap<String, String>,
    /// Monotonic epoch incremented on each device's `snapshot_id` rotation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    device_epochs: BTreeMap<String, u64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Fact {
    position: u64,
    #[serde(default)]
    identity_epoch: u64,
    source: ReferenceSource,
    device: String,
    application: Option<String>,
    #[serde(default)]
    explicit_owner: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window: Option<String>,
    name: Option<String>,
    enabled: UiEnabledState,
    protected: bool,
    actions: Vec<UiSemanticActionKind>,
}

impl UiReferenceState {
    pub(super) fn desktop_position(&mut self, message: &str) -> bool {
        if self.desktop.positions.contains_key(message) {
            return false;
        }
        // Prevent retired/archived messages from receiving a fresh position
        // above `retired_position_watermark` if re-observed later.
        let already_retired = self.desktop.retired_position_watermark > 0
            && self
                .desktop
                .facts
                .values()
                .any(|f| matches!(&f.source, ReferenceSource::Message(id) if id == message));
        if already_retired {
            return false;
        }
        self.desktop.next += 1;
        self.desktop
            .positions
            .insert(message.into(), self.desktop.next);
        true
    }

    pub(super) fn observe_desktop(
        &mut self,
        source: ReferenceSource,
        message: &str,
        value: &Value,
        call: Option<&str>,
        envelope: Option<&desk_agent_protocol::data_lineage::DataEnvelope>,
    ) -> bool {
        let Some(body) = value.get("ReadContext") else {
            return false;
        };
        let device = envelope
            .and_then(|e| e.provenance.source_object_id.as_deref())
            .and_then(|id| id.strip_suffix(call?)?.strip_suffix(':'))
            .unwrap_or_default();
        let Some(&position) = self.desktop.positions.get(message) else {
            return false;
        };
        if position <= self.desktop.retired_position_watermark {
            return false;
        }
        let identity_epoch = self.desktop.device_epochs.get(device).copied().unwrap_or(0);
        let mut changed = false;
        let ui = &body["DesktopUiInspect"];
        let application = ui["application_token"].as_str().filter(|s| !s.is_empty());
        let adapter = serde_json::from_value(ui["adapter"]["kind"].clone()).ok();
        let mut save = |reference: &Value, node: &Value, name: &Value| {
            let Some((prefix, token)) = native_reference(reference) else {
                return;
            };
            let Some(alias) = self.exact_alias(prefix, &token, reference).cloned() else {
                return;
            };
            if self
                .desktop
                .facts
                .get(&alias)
                .is_some_and(|fact| fact.position >= position)
            {
                return;
            }
            let enabled: UiEnabledState =
                serde_json::from_value(node["enabled"].clone()).unwrap_or(UiEnabledState::Unknown);
            let protected = node["is_protected"].as_bool().unwrap_or(true);
            let actions = if prefix == "e" && enabled.check_action(adapter, protected, true).is_ok()
            {
                serde_json::from_value(node["supported_actions"].clone()).unwrap_or_default()
            } else {
                Vec::new()
            };
            self.desktop.facts.insert(
                alias,
                Fact {
                    position,
                    identity_epoch,
                    source: source.clone(),
                    device: device.into(),
                    application: application.map(str::to_owned),
                    explicit_owner: application.is_some(),
                    window: node["location"]["window"]["token"]
                        .as_str()
                        .map(str::to_owned),
                    name: (prefix == "a")
                        .then(|| name.as_str().map(str::to_owned))
                        .flatten(),
                    enabled,
                    protected,
                    actions,
                },
            );
            changed = true;
        };
        let session = &body["DesktopSessionInspect"];
        save(&session["session"], &Value::Null, &Value::Null);
        save(
            &session["active_application"],
            &Value::Null,
            &session["active_application_name"],
        );
        for node in crate::ui_model_output::observed_nodes(ui) {
            save(&node["object_ref"], node, &node["name"]);
            save(&node["location"]["window"], &Value::Null, &Value::Null);
        }
        // Scope references are device-issued roots only. Never associate
        // the action state of a matched element with a scope alias.
        for scope in ui["context_ancestors"].as_array().into_iter().flatten() {
            save(&scope["object_ref"], &Value::Null, &Value::Null);
        }
        for window in ui["owner_selectable_windows"]
            .as_array()
            .into_iter()
            .flatten()
        {
            save(&window["object_ref"], &Value::Null, &Value::Null);
        }
        changed
    }

    /// Only an accepted delivery can expose a newly registered object. The original
    /// observation remains intact for history and for a later, narrower inspection.
    pub(crate) fn commit_visible_ui(&mut self, shown: &BTreeMap<String, BTreeSet<String>>) {
        if shown.is_empty() {
            return;
        }
        for (id, entry) in &self.entries {
            if !matches!(entry.prefix.as_str(), "a" | "w" | "e") {
                continue;
            }
            let mut previously_known = false;
            let mut visible = false;
            for source in &entry.sources {
                if let ReferenceSource::Message(msg) = source
                    && let Some(ids) = shown.get(msg)
                {
                    visible |= ids.contains(id);
                } else {
                    previously_known = true;
                }
            }
            if visible {
                self.desktop.withheld.remove(id);
            } else if !previously_known {
                self.desktop.withheld.insert(id.clone());
            }
        }
    }

    pub(super) fn prune_desktop(&mut self, sources: &BTreeSet<String>) -> bool {
        let before = self.desktop.positions.len() + self.desktop.facts.len();
        // Advance `retired_position_watermark` BEFORE draining `positions` so we
        // still see the position of every message leaving the hot window.
        let retired_max = self
            .desktop
            .positions
            .iter()
            .filter(|(message, _)| !sources.contains(*message))
            .map(|(_, &pos)| pos)
            .max()
            .unwrap_or(0);
        if retired_max > self.desktop.retired_position_watermark {
            self.desktop.retired_position_watermark = retired_max;
        }
        self.desktop
            .withheld
            .retain(|alias| self.entries.contains_key(alias));
        self.desktop
            .positions
            .retain(|message, _| sources.contains(message));
        self.desktop
            .facts
            .retain(|alias, _| self.entries.contains_key(alias));
        before != self.desktop.positions.len() + self.desktop.facts.len()
    }

    pub(super) fn desktop_identity(
        &mut self,
        device: &crate::request_devices::RequestDevice,
    ) -> bool {
        let Some((target, readiness)) = device
            .read_target
            .as_ref()
            .zip(device.native_readiness.as_ref())
        else {
            return false;
        };
        let Some(identity) = readiness
            .context_references
            .iter()
            .find(|r| r.capability == desk_agent_protocol::Capability::DesktopInspectUi)
            .map(|r| &r.object_ref.snapshot_id)
        else {
            return false;
        };
        if self.desktop.identities.get(&target.device_id) == Some(identity) {
            return false;
        }
        self.desktop
            .identities
            .insert(target.device_id.clone(), identity.clone());
        let next_epoch = self
            .desktop
            .device_epochs
            .entry(target.device_id.clone())
            .and_modify(|epoch| *epoch = epoch.saturating_add(1))
            .or_insert(1);
        let current_epoch = *next_epoch;
        // Fail-closed: invalidate stale facts for this device AND any legacy
        // device-less (`""`) facts from prior snapshot epochs.
        self.desktop.facts.retain(|_, fact| {
            if fact.device == target.device_id {
                fact.identity_epoch == current_epoch
            } else {
                !fact.device.is_empty()
            }
        });
        true
    }

    pub(crate) fn desktop_indexed(&self, reference: &ObjectRef) -> bool {
        serde_json::to_value(reference)
            .ok()
            .and_then(|value| {
                self.exact_alias(
                    object_kind_prefix(reference.object_kind),
                    &reference.token,
                    &value,
                )
            })
            .is_some_and(|alias| self.desktop.facts.contains_key(alias))
    }

    pub(crate) fn restrict_observation_values(&self, value: &mut Value) {
        let Some(ui) = value
            .pointer_mut("/ReadContext/DesktopUiInspect")
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        for node in crate::ui_model_output::observed_nodes_mut(ui) {
            if ["value", "text_selection", "editable", "range", "expansion"]
                .iter()
                .all(|key| node.get(key).is_none())
            {
                continue;
            }
            let current = serde_json::from_value::<ObjectRef>(node["object_ref"].clone())
                .ok()
                .as_ref()
                .and_then(|r| self.fact(r, ""));
            if (node["is_protected"] == true || current.is_none_or(|f| f.protected))
                && let Some(fields) = node.as_object_mut()
            {
                fields.remove("value");
                fields.remove("editable");
                fields.remove("range");
                fields.remove("expansion");
                fields.remove("text_selection");
            }
        }
    }

    fn fact(&self, reference: &ObjectRef, device: &str) -> Option<&Fact> {
        let id = self.exact_alias(
            object_kind_prefix(reference.object_kind),
            &reference.token,
            &serde_json::to_value(reference).ok()?,
        )?;
        self.fact_by_alias(id, device)
    }

    pub(crate) fn can_show_attached_focus(&self, id: &str) -> bool {
        self.fact_by_alias(id, "")
            .is_some_and(|fact| !fact.protected)
    }

    pub(crate) fn observed_actions(&self, id: &str) -> &[UiSemanticActionKind] {
        self.fact_by_alias(id, "")
            .map_or(&[], |fact| fact.actions.as_slice())
    }

    fn fact_by_alias(&self, id: &str, device: &str) -> Option<&Fact> {
        let entry = self.entries.get(id)?;
        let fact = self.desktop.facts.get(id)?;
        let current_epoch = self
            .desktop
            .device_epochs
            .get(&fact.device)
            .copied()
            .unwrap_or(0);
        (entry.sources.contains(&fact.source)
            && fact.identity_epoch == current_epoch
            && (device.is_empty() || fact.device == device)
            && self
                .desktop
                .identities
                .get(&fact.device)
                .is_none_or(|mark| entry.reference["snapshot_id"] == *mark))
        .then_some(fact)
    }

    pub(crate) fn desktop_review_source(
        &self,
        reference: &ObjectRef,
        device: &str,
    ) -> Option<(&str, Option<&str>)> {
        if reference.token.starts_with("scope-") {
            return None;
        }
        let fact = self.fact(reference, device)?;
        let ReferenceSource::Message(id) = &fact.source else {
            return None;
        };
        Some((id, fact.application.as_deref()))
    }

    pub(crate) fn desktop_element(&self, token: &str, device: &str) -> bool {
        self.native_index
            .get(&("e".into(), token.into()))
            .is_some_and(|aliases| {
                aliases.iter().any(|alias| {
                    self.entries
                        .get(alias)
                        .and_then(|entry| {
                            serde_json::from_value::<ObjectRef>(entry.reference.clone()).ok()
                        })
                        .is_some_and(|reference| self.desktop_observed(&reference, device))
                })
            })
    }

    /// The worker issues the application, controls and windows in one identity generation.
    /// This evidence applies to this target only, never to a standalone application grant.
    pub(crate) fn action_owner(&self, target: &ObjectRef, device: &str) -> Option<ObjectRef> {
        if !matches!(
            target.object_kind,
            ObjectKind::UiElement | ObjectKind::Window
        ) || target.token.starts_with("scope-")
        {
            return None;
        }
        let fact = self.fact(target, device)?;
        let owner = ObjectRef {
            object_kind: ObjectKind::Application,
            token: fact.application.clone()?,
            snapshot_id: target.snapshot_id.clone(),
        };
        fact.explicit_owner.then_some(owner)
    }

    pub(crate) fn in_window(&self, target: &ObjectRef, window: &ObjectRef, device: &str) -> bool {
        self.fact(target, device)
            .is_some_and(|f| f.window.as_ref() == Some(&window.token))
            && target.snapshot_id == window.snapshot_id
    }

    pub(crate) fn desktop_observed(&self, reference: &ObjectRef, device: &str) -> bool {
        self.fact(reference, device).is_some()
    }

    pub(crate) fn application_label(&self, reference: &ObjectRef, device: &str) -> Option<&str> {
        self.fact(reference, device)?.name.as_deref()
    }

    pub(crate) fn preflight_ui(
        &self,
        call: &ToolCall,
        device: &str,
    ) -> Result<(), crate::ui_model_ids::ResolutionFailure<'_>> {
        if call.name != "desktop_run_ui_actions" {
            return Ok(());
        }
        for (index, step) in crate::application_batch::actions(call)?
            .into_iter()
            .enumerate()
        {
            let ComputerActionKind::UiInApplication {
                application,
                action,
            } = step.action
            else {
                unreachable!()
            };
            let reject = |reason: &str| {
                crate::ui_model_ids::ResolutionFailure::from(invalid(&format!(
                    "Step {}: {reason}. Choose an unprotected control in the same application listing the requested action after +. No steps ran.",
                    index + 1
                )))
            };
            let node = self
                .fact(&step.target, device)
                .ok_or_else(|| reject("Control observation is missing or stale"))?;
            if self.action_owner(&step.target, device).as_ref() != Some(&application) {
                return Err(reject(
                    "Control does not belong to this observed application",
                ));
            }
            if node.protected {
                return Err(reject("Protected control"));
            }
            match node.enabled {
                UiEnabledState::Enabled | UiEnabledState::Unsupported => {}
                UiEnabledState::Disabled => return Err(reject("Control is disabled")),
                UiEnabledState::Unknown => {
                    return Err(reject(
                        "Control enabled state is unknown. Inspect the target again",
                    ));
                }
            }
            use desk_agent_protocol::computer_use::UiSemanticAction as Action;
            let kind = match action {
                Action::Invoke => UiSemanticActionKind::Invoke,
                Action::Select => UiSemanticActionKind::Select,
                Action::Toggle { .. } => UiSemanticActionKind::Toggle,
                Action::Focus => UiSemanticActionKind::Focus,
                Action::SetValue { .. } => UiSemanticActionKind::SetValue,
                Action::SetRangeValue { .. } => UiSemanticActionKind::SetRangeValue,
                Action::SetExpanded { .. } => UiSemanticActionKind::SetExpanded,
                Action::Scroll { .. } => UiSemanticActionKind::Scroll,
            };
            if !node.actions.contains(&kind) {
                let name = crate::ui_model_ids::action_name(kind);
                let mut failure = reject(&format!("Control does not support {name}"));
                if let ReferenceSource::Message(id) = &node.source {
                    failure.unsupported = Some((id, &node.actions));
                }
                return Err(failure);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ToolCallRef;
    use serde_json::json;

    fn message(id: &str, enabled: Value, protected: bool, supported: Value) -> ChatMessage {
        ChatMessage::tool_result(id,id,json!({"ReadContext":{"DesktopUiInspect":{
            "application_token":"owner", "adapter":{"kind":"macos_accessibility"}, "nodes":[
                {"object_ref":reference("application","owner"),"name":"Calendar"},
                {"object_ref":reference("ui_element","item"),"enabled":enabled,"is_protected":protected,"supported_actions":supported}
            ]
        }}}).to_string())
    }

    fn reference(kind: &str, token: &str) -> Value {
        json!({"object_kind":kind,"token":token,"snapshot_id":"generation"})
    }

    fn batch(kind: &str) -> ToolCall {
        let action = match kind {
            "scroll" => json!({"kind":kind,"params":{"horizontal":0,"vertical":1}}),
            "toggle" | "set_expanded" => json!({"kind":kind,"params":{"desired":true}}),
            "set_range_value" => json!({"kind":kind,"params":{"value":37.5}}),
            "set_value" => json!({"kind":kind,"params":{"value":"private-draft"}}),
            _ => json!({"kind":kind}),
        };
        ToolCall{id:"write".into(),name:"desktop_run_ui_actions".into(),arguments_json:json!({
            "application":reference("application","owner"),"target":reference("ui_element","item"),"action":action,
            "remaining_steps":[]
        }).to_string()}
    }

    fn history() -> Vec<ChatMessage> {
        vec![
            ChatMessage::agent_tool_calls(
                "model",
                "",
                ["z", "a"]
                    .map(|id| ToolCallRef {
                        id: id.into(),
                        name: "desktop_inspect_ui".into(),
                        arguments_json: "{}".into(),
                    })
                    .to_vec(),
            ),
            message("z", json!("enabled"), false, json!(["invoke"])),
            message("a", json!("disabled"), false, json!(["focus"])),
        ]
    }

    #[test]
    fn an_attached_focus_uses_the_same_protection_and_action_facts_as_a_match() {
        let mut history = history();
        history[2] = message("a", json!("enabled"), true, json!([]));
        let mut raw: Value = serde_json::from_str(&history[1].text).unwrap();
        let ui = &mut raw["ReadContext"]["DesktopUiInspect"];
        let mut focus = ui["nodes"].as_array_mut().unwrap().pop().unwrap();
        focus["focused"] = true.into();
        focus["editable"] = true.into();
        focus["text_selection"] = "range".into();
        ui["focus_node"] = focus;
        history[1].replace_identifiers(raw.to_string());
        let mut refs = UiReferenceState::default();
        for (len, allowed) in [(2, true), (3, false)] {
            refs.observe(&history[..len]).unwrap();
            let alias = refs.unique_alias(&["e"], "item").unwrap();
            assert_eq!(refs.can_show_attached_focus(alias), allowed);
            assert_eq!(
                refs.observed_actions(alias)
                    .contains(&UiSemanticActionKind::Invoke),
                allowed
            );
            let mut projected = raw.clone();
            refs.restrict_observation_values(&mut projected);
            let node = &projected["ReadContext"]["DesktopUiInspect"]["focus_node"];
            assert_eq!(node.get("text_selection").is_some(), allowed);
            assert_eq!(node.get("editable").is_some(), allowed);
        }
    }

    #[test]
    fn editing_facts_without_a_value_are_removed_after_protection_changes() {
        let mut history = history();
        history[2] = message("a", json!("enabled"), true, json!([]));
        let mut raw: Value = serde_json::from_str(&history[1].text).unwrap();
        let item = &mut raw["ReadContext"]["DesktopUiInspect"]["nodes"][1];
        item["focused"] = true.into();
        item["text_selection"] = "range".into();
        item["range"] = json!({"value":12});
        item["expansion"] = "collapsed".into();
        item["editable"] = false.into();
        let mut refs = UiReferenceState::default();
        for (len, allowed) in [(0, false), (2, true), (3, false)] {
            refs.observe(&history[..len]).unwrap();
            let mut projected = raw.clone();
            refs.restrict_observation_values(&mut projected);
            let item = &projected["ReadContext"]["DesktopUiInspect"]["nodes"][1];
            assert_eq!(item.get("text_selection").is_some(), allowed);
            assert_eq!(item.get("range").is_some(), allowed);
            assert_eq!(item.get("expansion").is_some(), allowed);
            assert_eq!(item.get("editable").is_some(), allowed);
        }
    }

    #[test]
    fn newest_observation_is_by_message_order_and_removing_it_never_revives_old_actions() {
        let history = history();
        let mut refs = UiReferenceState::default();
        refs.observe(&history).unwrap();
        assert!(
            refs.preflight_ui(&batch("invoke"), "")
                .unwrap_err()
                .error
                .message
                .contains("disabled")
        );
        let mut refs: UiReferenceState =
            serde_json::from_value(serde_json::to_value(&refs).unwrap()).unwrap();
        let late = ReferenceSource::Attachment {
            id: "old".into(),
            message: "z".into(),
        };
        let body = serde_json::from_str(&history[1].text).unwrap();
        assert!(!refs.observe_desktop(late, "z", &body, None, None));
        assert!(
            refs.preflight_ui(&batch("focus"), "")
                .unwrap_err()
                .error
                .message
                .contains("disabled")
        );
        refs.retain_sources(&BTreeSet::from(["z".into()]), &BTreeSet::new());
        refs.observe(&history[..2]).unwrap();
        assert!(refs.preflight_ui(&batch("invoke"), "").is_err());
    }

    #[test]
    fn action_names_and_eligibility_follow_the_concrete_control() {
        let mut history = history();
        history.pop();
        for kind in [
            "invoke",
            "toggle",
            "select",
            "set_value",
            "set_range_value",
            "set_expanded",
            "scroll",
            "focus",
        ] {
            for allowed in [false, true] {
                let supported = if allowed { json!([kind]) } else { json!([]) };
                history[1] = message("z", json!("enabled"), false, supported);
                let mut refs = UiReferenceState::default();
                refs.observe(&history).unwrap();
                let result = refs.preflight_ui(&batch(kind), "");
                if allowed {
                    result.unwrap();
                } else {
                    let failure = result.unwrap_err();
                    let (source, actions) = failure.unsupported.unwrap();
                    assert_eq!(source, "z");
                    assert!(actions.is_empty());
                    assert!(
                        failure
                            .error
                            .message
                            .contains(&format!("does not support {kind}."))
                    );
                    assert!(!failure.error.message.contains("private-draft"));
                }
                let wrong_device = refs.preflight_ui(&batch(kind), "other").unwrap_err();
                assert!(wrong_device.unsupported.is_none());
            }
        }
    }

    #[test]
    fn selection_depends_on_the_exact_control_even_when_labels_match() {
        let mut history = history();
        history.pop();
        let mut body: Value = serde_json::from_str(&history[1].text).unwrap();
        let nodes = body["ReadContext"]["DesktopUiInspect"]["nodes"]
            .as_array_mut()
            .unwrap();
        nodes[1]["name"] = json!("Choice");
        nodes[1]["supported_actions"] = json!(["invoke", "select"]);
        let mut sibling = nodes[1].clone();
        sibling["object_ref"] = reference("ui_element", "other");
        sibling["supported_actions"] = json!(["invoke", "toggle", "focus"]);
        nodes.push(sibling);
        history[1].text = body.to_string();
        let mut refs = UiReferenceState::default();
        refs.observe(&history).unwrap();
        let mut call = batch("select");
        refs.preflight_ui(&call, "").unwrap();
        let mut args: Value = serde_json::from_str(&call.arguments_json).unwrap();
        args["target"] = reference("ui_element", "other");
        call.arguments_json = args.to_string();
        let failure = refs.preflight_ui(&call, "").unwrap_err();
        assert_eq!(failure.unsupported.unwrap().0, "z");
        assert!(
            failure
                .error
                .message
                .contains("Step 1: Control does not support select")
        );
    }

    #[test]
    fn preflight_uses_concrete_control_and_action() {
        let mut history = history();
        history.pop();
        for (enabled, protected, expected) in [
            (json!("unknown"), false, "unknown"),
            (json!("enabled"), true, "Protected"),
            (json!("enabled"), false, "does not support"),
            (json!("unsupported"), false, "does not support"),
        ] {
            history[1] = message("z", enabled, protected, json!(["focus"]));
            let mut refs = UiReferenceState::default();
            refs.observe(&history).unwrap();
            let failure = refs.preflight_ui(&batch("scroll"), "").unwrap_err();
            assert_eq!(
                failure.unsupported.is_some(),
                expected == "does not support"
            );
            let error = failure.error;
            assert!(error.message.contains("Step 1"), "{error:?}");
            assert!(error.message.contains(expected), "{error:?}");
            if expected == "does not support" {
                refs.preflight_ui(&batch("focus"), "").unwrap();
                refs.desktop.identities.insert("".into(), "rotated".into());
                assert!(refs.preflight_ui(&batch("focus"), "").is_err());
            }
        }
    }
}
