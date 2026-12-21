//! Keep action facts beside retained aliases. Original message order also orders late attachments.
use super::*;
use desk_agent_protocol::computer_use::{ComputerActionKind, UiSemanticActionKind};

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Desktop {
    #[serde(default)]
    readbacks: BTreeMap<String, Readback>,
    #[serde(skip)]
    current_result: Option<String>,
    next: u64,
    positions: BTreeMap<String, u64>,
    facts: BTreeMap<String, Fact>,
    identities: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Fact {
    position: u64,
    source: ReferenceSource,
    device: String,
    application: Option<String>,
    name: Option<String>,
    enabled: Option<bool>,
    protected: bool,
    actions: Vec<UiSemanticActionKind>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Readback {
    message: String,
    source: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
    matched: Option<bool>,
}

impl UiReferenceState {
    pub(crate) fn note_action_receipt(&mut self, message: String) {
        self.desktop.current_result = Some(message);
    }

    pub(crate) fn current_receipt(&mut self) -> Option<String> {
        self.desktop.current_result.take()
    }

    pub(crate) fn claim_readback(&mut self, message: &str, receipt: &str) -> bool {
        let std::collections::btree_map::Entry::Vacant(slot) =
            self.desktop.readbacks.entry(receipt.into())
        else {
            return false;
        };
        slot.insert(Readback {
            message: message.into(),
            source: None,
            matched: None,
        });
        true
    }

    pub(crate) fn record_readback(
        &mut self,
        receipt: &str,
        source: desk_agent_protocol::data_lineage::DataEnvelope,
        matched: Option<bool>,
    ) {
        if let Some(claim) = self.desktop.readbacks.get_mut(receipt) {
            claim.source = Some(source);
            claim.matched = matched;
        }
    }

    pub(super) fn desktop_position(&mut self, message: &str) -> bool {
        if self.desktop.positions.contains_key(message) {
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
        let mut changed = false;
        let ui = &body["DesktopUiInspect"];
        let nodes = ui["nodes"].as_array().map_or(&[][..], Vec::as_slice);
        let application = ui["application_token"].as_str().or_else(|| {
            nodes
                .iter()
                .find(|node| node["object_ref"]["object_kind"] == "application")
                .and_then(|node| node["object_ref"]["token"].as_str())
        });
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
            self.desktop.facts.insert(
                alias,
                Fact {
                    position,
                    source: source.clone(),
                    device: device.into(),
                    application: application.map(str::to_owned),
                    name: (prefix == "a")
                        .then(|| name.as_str().map(str::to_owned))
                        .flatten(),
                    enabled: node["enabled"].as_bool(),
                    protected: node["is_protected"].as_bool().unwrap_or(true),
                    actions: serde_json::from_value(node["supported_actions"].clone())
                        .unwrap_or_default(),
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
        for node in nodes {
            save(&node["object_ref"], node, &node["name"]);
            save(&node["location"]["window"], &Value::Null, &Value::Null);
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

    pub(super) fn prune_desktop(&mut self, sources: &BTreeSet<String>) -> bool {
        let before = self.desktop.positions.len() + self.desktop.facts.len();
        // Discard evidence together with its source, but preserve the one-use
        // receipt key across context pruning and delayed completion delivery.
        let mut changed = false;
        for record in self.desktop.readbacks.values_mut() {
            if !sources.contains(&record.message) && record.source.take().is_some() {
                record.matched = None;
                changed = true;
            }
        }
        self.desktop
            .positions
            .retain(|message, _| sources.contains(message));
        self.desktop
            .facts
            .retain(|alias, _| self.entries.contains_key(alias));
        changed || before != self.desktop.positions.len() + self.desktop.facts.len()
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
            .find(|r| r.capability == desk_agent_protocol::Capability::DesktopUiInspect)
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
        let Some(nodes) = value
            .pointer_mut("/ReadContext/DesktopUiInspect/nodes")
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        for node in nodes {
            if node.get("value").is_none() {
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
            }
        }
    }

    fn fact(&self, reference: &ObjectRef, device: &str) -> Option<&Fact> {
        let id = self.exact_alias(
            object_kind_prefix(reference.object_kind),
            &reference.token,
            &serde_json::to_value(reference).ok()?,
        )?;
        let entry = self.entries.get(id)?;
        let fact = self.desktop.facts.get(id)?;
        (entry.sources.contains(&fact.source)
            && (device.is_empty() || fact.device == device)
            && self
                .desktop
                .identities
                .get(&fact.device)
                .is_none_or(|mark| *mark == reference.snapshot_id))
        .then_some(fact)
    }

    pub(crate) fn desktop_review_source(
        &self,
        reference: &ObjectRef,
        device: &str,
    ) -> Option<(&str, Option<&str>)> {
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

    pub(crate) fn desktop_observed(&self, reference: &ObjectRef, device: &str) -> bool {
        self.fact(reference, device).is_some()
    }

    pub(crate) fn application_label(&self, reference: &ObjectRef, device: &str) -> Option<&str> {
        self.fact(reference, device)?.name.as_deref()
    }

    pub(crate) fn preflight_ui(&self, call: &ToolCall, device: &str) -> Result<(), AgentError> {
        if call.name != "execute_ui_actions" {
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
                invalid(&format!(
                    "Step {}: {reason}. Use inspect_desktop_ui on the same application and choose an enabled, unprotected control listing the requested action after +. Focus takes only {{\"kind\":\"focus\"}}. No steps ran.",
                    index + 1
                ))
            };
            let app = self
                .fact(&application, device)
                .ok_or_else(|| reject("Application observation is missing or stale"))?;
            let node = self
                .fact(&step.target, device)
                .ok_or_else(|| reject("Control observation is missing or stale"))?;
            if node.device != app.device || node.application.as_ref() != Some(&application.token) {
                return Err(reject(
                    "Control does not belong to this observed application",
                ));
            }
            if node.protected {
                return Err(reject("Protected control"));
            }
            match node.enabled {
                Some(true) => {}
                Some(false) => return Err(reject("Control is disabled")),
                None => return Err(reject("Control enabled state is unknown")),
            }
            use desk_agent_protocol::computer_use::UiSemanticAction as Action;
            let kind = match action {
                Action::Invoke => UiSemanticActionKind::Invoke,
                Action::Select => UiSemanticActionKind::Select,
                Action::Toggle { .. } => UiSemanticActionKind::Toggle,
                Action::Focus => UiSemanticActionKind::Focus,
                Action::SetValue { .. } => UiSemanticActionKind::SetValue,
                Action::Scroll { .. } => UiSemanticActionKind::Scroll,
            };
            if !node.actions.contains(&kind) {
                return Err(reject("Control does not support this action"));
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
            "application_token":"owner", "nodes":[
                {"object_ref":reference("application","owner"),"name":"Calendar"},
                {"object_ref":reference("ui_element","item"),"enabled":enabled,"is_protected":protected,"supported_actions":supported}
            ]
        }}}).to_string())
    }

    fn reference(kind: &str, token: &str) -> Value {
        json!({"object_kind":kind,"token":token,"snapshot_id":"generation","expires_at":""})
    }

    fn batch(kind: &str) -> ToolCall {
        let action = if kind == "scroll" {
            json!({"kind":kind,"params":{"horizontal":0,"vertical":1}})
        } else {
            json!({"kind":kind})
        };
        ToolCall{id:"write".into(),name:"execute_ui_actions".into(),arguments_json:json!({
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
                        name: "inspect_desktop_ui".into(),
                        arguments_json: "{}".into(),
                    })
                    .to_vec(),
            ),
            message("z", json!(true), false, json!(["invoke"])),
            message("a", json!(false), false, json!(["focus"])),
        ]
    }

    #[test]
    fn newest_observation_is_by_message_order_and_removing_it_never_revives_old_actions() {
        let history = history();
        let mut refs = UiReferenceState::default();
        refs.observe(&history).unwrap();
        assert!(
            refs.preflight_ui(&batch("invoke"), "")
                .unwrap_err()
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
                .message
                .contains("disabled")
        );
        refs.retain_sources(&BTreeSet::from(["z".into()]), &BTreeSet::new());
        refs.observe(&history[..2]).unwrap();
        assert!(refs.preflight_ui(&batch("invoke"), "").is_err());
    }

    #[test]
    fn claim_persists_while_delivery_marker_does_not() {
        let mut refs = UiReferenceState::default();
        refs.note_action_receipt("message".into());
        assert!(refs.claim_readback("message", "receipt"));
        let mut restored: UiReferenceState =
            serde_json::from_str(&serde_json::to_string(&refs).unwrap()).unwrap();
        assert!(restored.current_receipt().is_none());
        assert!(!restored.claim_readback("other", "receipt"));
        restored.prune_desktop(&BTreeSet::new());
        assert!(!restored.claim_readback("delayed", "receipt"));
        assert!(restored.claim_readback("other", "another generation"));
    }

    #[test]
    fn preflight_uses_concrete_control_and_action() {
        let mut history = history();
        history.pop();
        for (enabled, protected, expected) in [
            (json!(null), false, "unknown"),
            (json!(true), true, "Protected"),
            (json!(true), false, "does not support"),
        ] {
            history[1] = message("z", enabled, protected, json!(["focus"]));
            let mut refs = UiReferenceState::default();
            refs.observe(&history).unwrap();
            let error = refs.preflight_ui(&batch("scroll"), "").unwrap_err();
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
