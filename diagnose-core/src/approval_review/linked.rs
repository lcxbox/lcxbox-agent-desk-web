//! Action-specific observations for the reviewer. No lookup by display text.
use super::*;
use crate::chat::ChatMessage;
use crate::proposal_review::provenance::{ReviewedEvidence, text_digest};
use desk_agent_protocol::computer_use::ObjectRef;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LinkedEvidence {
    device: Option<(String, String)>,
    facts: Vec<Fact>,
    /// Additional mandatory source messages for capacity accounting only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    budget_sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Fact {
    observation: Value,
    messages: Vec<ReviewedEvidence>,
    directory: Option<(String, String)>,
    query: Option<FocusQuery>,
    aliases: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FocusQuery {
    request: String,
    call: String,
    result: String,
    arguments_sha256: String,
}

impl FocusQuery {
    fn matches(&self, session: &PersistedAgentSession) -> bool {
        let Some(request) = review_evidence_message(session, &self.request) else {
            return false;
        };
        let Some(result) = review_evidence_message(session, &self.result) else {
            return false;
        };
        result.tool_call_id.as_deref() == Some(&self.call)
            && request.tool_calls.iter().any(|call| {
                call.id == self.call
                    && call.name == crate::tool_names::DESKTOP_INSPECT_UI
                    && text_digest(&call.arguments_json) == self.arguments_sha256
            })
    }
}

// Only the latest uninterrupted device observation can describe the first step.
// Stable target metadata remains useful even after this state has expired.
fn latest_observation(session: &PersistedAgentSession, source: &str) -> bool {
    session
        .conversation
        .iter()
        .rev()
        .find(|m| {
            matches!(
                m.role,
                ChatRole::User | ChatRole::Tool | ChatRole::UntrustedOutput | ChatRole::SystemEvent
            )
        })
        .is_some_and(|m| m.message_id == source && m.is_tool_evidence())
}

fn include_observed_state(node: &Value, note: &mut Value) {
    for key in ["focused", "selected", "editable", "text_selection"] {
        if !node[key].is_null() {
            note["observed_state"][key] = node[key].clone();
        }
    }
}

impl LinkedEvidence {
    pub(super) fn include_call(&mut self, session: &PersistedAgentSession, call: &str) {
        if !self.facts.is_empty()
            && let Some(m) = session
                .conversation
                .iter()
                .rev()
                .find(|m| m.tool_calls.iter().any(|c| c.id == call))
            && !self.budget_sources.contains(&m.message_id)
        {
            self.budget_sources.push(m.message_id.clone());
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.device.is_none() && self.facts.is_empty()
    }
    pub(super) fn device_alias(&self) -> Option<&str> {
        self.device.as_ref().map(|(_, alias)| alias.as_str())
    }
    pub(super) fn observations(&self) -> Vec<&Value> {
        self.facts.iter().map(|f| &f.observation).collect()
    }
    pub(crate) fn messages(&self) -> impl Iterator<Item = &ReviewedEvidence> {
        self.facts.iter().flat_map(|f| &f.messages)
    }
    pub(crate) fn message_ids(&self) -> impl Iterator<Item = &str> {
        self.messages().map(|e| e.event_id.as_str())
    }
    pub(crate) fn directories(&self) -> impl Iterator<Item = &(String, String)> {
        self.facts.iter().filter_map(|f| f.directory.as_ref())
    }
    pub(super) fn reference_count(&self, evidence: &[ApprovalEvidence]) -> usize {
        if self.facts.is_empty() {
            return evidence.len();
        }
        self.message_ids()
            .chain(evidence.iter().map(|e| e.event_id.as_str()))
            .collect::<BTreeSet<_>>()
            .len()
            + self.directories().collect::<BTreeSet<_>>().len()
    }
    pub(super) fn bytes(&self) -> usize {
        if self.is_empty() {
            0
        } else {
            serde_json::to_vec(self).map_or(usize::MAX, |s| s.len())
        }
    }
    pub(super) fn drop_optional(&mut self) -> bool {
        let removed = self.facts.pop().is_some();
        if self.facts.is_empty() {
            self.budget_sources.clear();
        }
        removed
    }

    pub(crate) fn require_current(
        &self,
        session: &PersistedAgentSession,
    ) -> Result<(), ApprovalReviewError> {
        let refs = &session.ui_references;
        if self
            .device
            .as_ref()
            .is_some_and(|(id, alias)| refs.device_alias_for_source(id) != Some(alias))
            || self.facts.iter().any(|fact| {
                let note = &fact.observation;
                let dynamic = !note["application_state"].is_null()
                    || !note["observed_state"].is_null()
                    || note["returned"]
                        .as_array()
                        .is_some_and(|nodes| nodes.iter().any(|n| !n["observed_state"].is_null()));
                (dynamic
                    && fact
                        .messages
                        .last()
                        .is_none_or(|m| !latest_observation(session, &m.event_id)))
                    || fact.query.as_ref().is_some_and(|q| !q.matches(session))
                    || fact.aliases.iter().any(|(alias, token)| {
                        refs.observed_reference(alias)
                            .is_none_or(|r| r["token"] != *token)
                    })
                    || fact.messages.iter().any(|source| {
                        review_evidence_message(session, &source.event_id)
                            .is_none_or(|m| text_digest(&m.text) != source.text_sha256)
                    })
            })
        {
            return Err(ApprovalReviewError::InvalidContext);
        }
        Ok(())
    }

    pub(super) fn fits(
        &self,
        candidate: &ApprovalReviewCandidate,
        session: &PersistedAgentSession,
    ) -> bool {
        let context = &candidate.context;
        if context.validate().is_err() {
            return false;
        }
        let ids = self
            .message_ids()
            .chain(context.evidence.iter().map(|e| e.event_id.as_str()))
            .chain(self.budget_sources.iter().map(String::as_str))
            .collect::<BTreeSet<_>>();
        let mut bytes = 0;
        for id in &ids {
            let Some(data) = review_evidence_message(session, id)
                .and_then(|m| crate::model_egress::message_content_bytes(m).ok())
            else {
                return false;
            };
            bytes += data.len();
        }
        let mut records = BTreeSet::new();
        for source in &context.secret_sources {
            if (source.conversation_id != session.conversation_id
                || !ids.contains(source.message_id.as_str()))
                && records.insert((&source.conversation_id, &source.message_id))
            {
                bytes += source.text.len();
            }
        }
        bytes
            + self
                .directories()
                .collect::<BTreeSet<_>>()
                .iter()
                .map(|(_, p)| p.len())
                .sum::<usize>()
            <= MAX_APPROVAL_CONTEXT_BYTES
    }
}

struct Selection<'a> {
    session: &'a PersistedAgentSession,
    device: &'a str,
    now: u64,
    links: LinkedEvidence,
}

impl Selection<'_> {
    fn message(&self, id: &str) -> Option<&ChatMessage> {
        let msg = review_evidence_message(self.session, id)?;
        let label = msg.data_envelope.as_ref()?;
        if label.sensitivity == desk_agent_protocol::data_lineage::Sensitivity::Secret
            || label.content.size_bytes() > MAX_APPROVAL_CONTEXT_BYTES as u64
            || !msg.image_data_urls.is_empty()
            || crate::model_egress::envelope_expires_by(label, self.now)
            || msg.text.len() > MAX_APPROVAL_CONTEXT_BYTES
            || msg.raw_result.is_some()
        {
            return None;
        }
        Some(msg)
    }

    fn add(
        &mut self,
        observation: Value,
        ids: &[&str],
        directory: Option<&str>,
        query: Option<FocusQuery>,
        aliases: Vec<(String, String)>,
    ) {
        if self.links.facts.len() >= MAX_APPROVAL_REFERENCES {
            return;
        }
        let mut messages = Vec::new();
        for id in ids {
            let Some(m) = self.message(id) else { return };
            messages.push(ReviewedEvidence {
                event_id: m.message_id.clone(),
                text_sha256: text_digest(&m.text),
            });
        }
        let directory = if let Some(id) = directory {
            let Ok(record) = crate::file_handles::record(self.session, self.device, id, self.now)
            else {
                return;
            };
            Some((id.to_owned(), record.proposal.canonical_path.clone()))
        } else {
            None
        };
        let fact = Fact {
            observation,
            messages,
            directory,
            query,
            aliases,
        };
        if !self.links.facts.contains(&fact) {
            self.links.facts.push(fact)
        }
    }

    fn desktop_scope(&mut self, tool: &str, input: &Value) {
        let refs = &self.session.ui_references;
        let target = match tool {
            crate::tool_names::DESKTOP_INSPECT_UI => input["root_id"]
                .as_str()
                .and_then(|id| refs.unique_alias(&["s", "a", "e", "w"], id))
                .and_then(|alias| refs.observed_reference(alias))
                .or_else(|| input.get("root")),
            crate::tool_names::DESKTOP_CAPTURE_SCREEN => input["window_id"]
                .as_str()
                .and_then(|id| refs.unique_alias(&["w"], id))
                .and_then(|alias| refs.observed_reference(alias)),
            crate::tool_names::DESKTOP_SEND_RAW_INPUT => input.get("target"),
            _ => None,
        };
        let Some(value) = target else { return };
        let Ok(reference) = serde_json::from_value::<ObjectRef>(value.clone()) else {
            return;
        };
        let Some(alias) = refs.projected_alias(value) else {
            return;
        };
        let Some((id, owner)) = refs.desktop_review_source(&reference, self.device) else {
            return;
        };
        let mut aliases = vec![(alias.into(), reference.token.clone())];
        let mut note = json!({"target":alias,"kind":reference.object_kind});
        let mut sources = vec![id];
        if let Some(name) = refs
            .application_label(&reference, self.device)
            .filter(|n| n.len() <= 256)
        {
            note["application_name"] = json!(name);
        } else if let Some(token) = owner
            && let Some(a) = refs.unique_alias(&["a"], token)
            && let Some(value) = refs.observed_reference(a)
            && let Ok(app) = serde_json::from_value::<ObjectRef>(value.clone())
            && let Some((source, _)) = refs.desktop_review_source(&app, self.device)
        {
            note["application"] = json!(a);
            aliases.push((a.into(), token.into()));
            if let Some(name) = refs
                .application_label(&app, self.device)
                .filter(|n| n.len() <= 256)
            {
                note["application_name"] = json!(name);
                if id != source {
                    sources.push(source)
                }
            }
        } else {
            return;
        }
        self.add(note, &sources, None, None, aliases);
    }

    fn desktop(&mut self, input: &Value) {
        let refs = &self.session.ui_references;
        let app = &input["application"];
        let Ok(application) = serde_json::from_value::<ObjectRef>(app.clone()) else {
            return;
        };
        let app_alias = refs.projected_alias(app);
        let a = app_alias.unwrap_or("target-owner");
        if let Some(a) = app_alias
            && let Some((source, _)) = refs.desktop_review_source(&application, self.device)
            && let Some(name) = refs
                .application_label(&application, self.device)
                .filter(|n| n.len() <= 256)
        {
            self.add(
                json!({"application":a,"name":name}),
                &[source],
                None,
                None,
                vec![(a.into(), application.token.clone())],
            );
        }
        for (i, step) in std::iter::once(input)
            .chain(input["remaining_steps"].as_array().into_iter().flatten())
            .enumerate()
        {
            if step["application"] != *app {
                continue;
            }
            let target = &step["target"];
            let Ok(reference) = serde_json::from_value::<ObjectRef>(target.clone()) else {
                continue;
            };
            let Some(alias) = refs.projected_alias(target) else {
                continue;
            };
            let Some((id, owner)) = refs.desktop_review_source(&reference, self.device) else {
                continue;
            };
            if owner != Some(application.token.as_str()) {
                continue;
            }
            let Some(result) = self.message(id) else {
                continue;
            };
            let Ok(mut body) = serde_json::from_str::<Value>(&result.text) else {
                continue;
            };
            refs.restrict_observation_values(&mut body);
            let ui = &body["ReadContext"]["DesktopUiInspect"];
            let mut observation =
                json!({"step":i+1,"target":alias,"application":a,"kind":target["object_kind"]});
            let node =
                crate::ui_model_output::observed_nodes(ui).find(|n| n["object_ref"] == *target);
            if i == 0
                && latest_observation(self.session, id)
                && ui["application_token"] == app["token"]
                && let Some(state @ ("foreground" | "background" | "hidden")) =
                    ui["application_state"].as_str()
            {
                observation["application_state"] = state.into();
            }
            if let Some(n) = node {
                if i == 0 && latest_observation(self.session, id) {
                    include_observed_state(n, &mut observation);
                }
                for key in ["role", "enabled", "is_protected"] {
                    if !n[key].is_null() {
                        observation[key] = n[key].clone()
                    }
                }
            }
            let mut aliases = vec![(alias.into(), reference.token.clone())];
            if let Some(a) = app_alias {
                aliases.push((a.into(), application.token.clone()));
            }
            self.add(observation, &[id], None, None, aliases);
            if i == 0 {
                if reference.object_kind == desk_agent_protocol::computer_use::ObjectKind::Window {
                    self.focus_query(app, target, a, alias);
                } else if let Some(window) = node.and_then(|n| n.pointer("/location/window"))
                    && let Some(id) = refs.projected_alias(window)
                {
                    self.focus_query(app, window, a, id);
                }
            }
        }
    }

    /// Later reads of the same application can replace a window's indexed
    /// observation without superseding the last keyboard-focus query.
    fn focus_query(&mut self, app: &Value, target: &Value, application: &str, window: &str) {
        let history = &self.session.conversation;
        let refs = &self.session.ui_references;
        for (index, result) in history.iter().enumerate().rev() {
            if result.role == ChatRole::User {
                break;
            }
            if !matches!(result.role, ChatRole::Tool | ChatRole::UntrustedOutput) {
                continue;
            }
            let Some(call) = result.tool_call_id.as_deref() else {
                break;
            };
            let Some((request, invocation)) = history[..index]
                .iter()
                .rev()
                .find_map(|m| m.tool_calls.iter().find(|c| c.id == call).map(|c| (m, c)))
            else {
                break;
            };
            // An installed-application lookup cannot move keyboard focus.
            // Its catalog entries do not identify the running application.
            if invocation.name == "app_list" && self.device_result(result) {
                continue;
            }
            if invocation.name != crate::tool_names::DESKTOP_INSPECT_UI
                || !self.device_result(result)
                || result.tool_ok == Some(false)
                || (result.tool_status.is_some() && !result.is_tool_evidence())
            {
                break;
            }
            let Ok(args) = serde_json::from_str::<Value>(&invocation.arguments_json) else {
                break;
            };
            let Ok(mut body) = serde_json::from_str::<Value>(&result.text) else {
                break;
            };
            refs.restrict_observation_values(&mut body);
            let ui = &body["ReadContext"]["DesktopUiInspect"];
            if ui["application_token"] != app["token"] {
                break;
            }
            let explicit = args["focused_only"] == true;
            let current = latest_observation(self.session, &result.message_id);
            let mut focused =
                crate::ui_model_output::observed_nodes(ui).filter(|n| n["focused"] == true);
            let first = focused.next();
            if !explicit {
                if first.is_none() {
                    continue;
                }
                if !current || focused.next().is_some() {
                    break;
                }
            }
            let root = args
                .get("root")
                .or_else(|| args.get("root_id"))
                .unwrap_or(&Value::Null);
            let root_alias = if root.is_null() {
                None
            } else if root == target
                || root == window
                || (*root == target["token"]
                    && root.as_str().and_then(|id| refs.unique_alias(&["w"], id)) == Some(window))
            {
                Some(window)
            } else if root == app
                || root == application
                || (*root == app["token"]
                    && root.as_str().and_then(|id| refs.unique_alias(&["a"], id))
                        == Some(application))
            {
                Some(application)
            } else {
                let id = if let Some(id) = root.as_str() {
                    refs.observed_reference(id)
                        .map(|_| id)
                        .or_else(|| refs.unique_alias(&["e"], id))
                } else {
                    refs.projected_alias(root)
                };
                let Some(id) = id else { break };
                let Some(object) = refs
                    .observed_reference(id)
                    .and_then(|value| serde_json::from_value::<ObjectRef>(value.clone()).ok())
                else {
                    break;
                };
                if object.object_kind != desk_agent_protocol::computer_use::ObjectKind::UiElement
                    || !refs.desktop_observed(&object, self.device)
                {
                    break;
                }
                Some(id)
            };
            let mut returned = vec![];
            let mut aliases = vec![(
                window.into(),
                target["token"].as_str().unwrap_or_default().into(),
            )];
            if let Some(a) = refs.projected_alias(app) {
                aliases.push((a.into(), app["token"].as_str().unwrap_or_default().into()));
            }
            if let Some(root_alias) = root_alias
                && root_alias != window
                && root_alias != application
                && let Some(token) = refs
                    .observed_reference(root_alias)
                    .and_then(|r| r["token"].as_str())
            {
                aliases.push((root_alias.into(), token.into()));
            }
            for node in crate::ui_model_output::observed_nodes(ui) {
                if !explicit && (node["focused"] != true || node["is_protected"] != false) {
                    continue;
                }
                let object = &node["object_ref"];
                if object != target && node["location"]["window"] != *target {
                    continue;
                }
                if let Some(alias) = refs.projected_alias(object)
                    && let Some(token) = object["token"].as_str()
                    && let Some(role) = node["role"].as_str().filter(|s| s.len() <= 96)
                {
                    aliases.push((alias.into(), token.into()));
                    let mut item = json!({"id":alias,"role":role});
                    if current {
                        include_observed_state(node, &mut item);
                    }
                    returned.push(item);
                }
                if returned.len() == 4 {
                    break;
                }
            }
            if returned.is_empty() {
                break;
            }
            let query = FocusQuery {
                request: request.message_id.clone(),
                call: call.into(),
                result: result.message_id.clone(),
                arguments_sha256: text_digest(&invocation.arguments_json),
            };
            let mut note = json!({"focused_only":explicit,"root":root_alias,"window":window,"returned":returned,
                "truncated":ui["truncated"].as_bool()==Some(true)});
            if current
                && let Some(state @ ("foreground" | "background" | "hidden")) =
                    ui["application_state"].as_str()
            {
                note["application_state"] = state.into();
            }
            self.add(
                note,
                &[&request.message_id, &result.message_id],
                None,
                Some(query),
                aliases,
            );
            break;
        }
    }
}

impl Selection<'_> {
    fn files(&mut self, tool: &str, input: &Value, resources: &[String]) {
        let refs = &self.session.ui_references;
        let output = crate::file_handles::creation_tool(tool);
        if output {
            let mut roots = self.session.file_scope.records().iter().filter(|record| {
                let p = &record.proposal;
                crate::file_handles::record(self.session, self.device, &p.request_id, self.now)
                    .is_ok()
                    && crate::capability_grant::fresh_object_resource_scope(std::slice::from_ref(
                        &p.directory,
                    ))
                    .iter()
                    .any(|label| resources.contains(label))
            });
            if let Some(root) = roots.next().filter(|_| roots.next().is_none()) {
                let p = &root.proposal;
                self.add(
                    json!({"output_directory":p.canonical_path}),
                    &[],
                    Some(&p.request_id),
                    None,
                    vec![],
                );
            }
        }
        let mut args = input.clone();
        crate::file_model_input::project_handles(tool, &mut args, Some(refs));
        for (index, source) in std::iter::once(&args)
            .chain(args.get("source"))
            .chain(args["sources"].as_array().into_iter().flatten())
            .enumerate()
        {
            let Some(alias) = source["file"].as_str() else {
                continue;
            };
            let Ok(file) = crate::file_handles::file(self.session, alias, self.device, self.now)
            else {
                continue;
            };
            let Some(record) = crate::file_handles::record(
                self.session,
                self.device,
                &file.directory_request_id,
                self.now,
            )
            .ok() else {
                continue;
            };
            let native = if index == 0 {
                input
            } else if input.get("source").is_some() {
                &input["source"]
            } else {
                &input["sources"][index - 1]
            };
            let Some(id) = [
                "file_version_id",
                "file_result_call_id",
                "source_message_id",
            ]
            .iter()
            .find_map(|key| native[*key].as_str()) else {
                continue;
            };
            if let Some(expected) = native["expected_sha256"].as_str()
                && file
                    .version
                    .as_ref()
                    .is_none_or(|v| v.message_id != id || v.sha256 != expected)
            {
                continue;
            }
            if file.listing.as_deref() != Some(id)
                && file.created.as_deref() != Some(id)
                && file.version.as_ref().is_none_or(|v| v.message_id != id)
            {
                continue;
            }
            let role = if matches!(tool, "file_update_text" | "file_delete_text") {
                "in_place"
            } else {
                "source"
            };
            self.add(json!({"file":alias,"position":index.max(1),"role":role,"directory":record.proposal.canonical_path,"name":file.name}), &[id],Some(&file.directory_request_id),None,vec![]);
        }
        if !output
            && let Some(id) = input["directory_request_id"].as_str()
            && self.links.directories().all(|(known, _)| known != id)
            && let Ok(record) = crate::file_handles::record(self.session, self.device, id, self.now)
        {
            self.add(
                json!({"directory":record.proposal.canonical_path}),
                &[],
                Some(id),
                None,
                vec![],
            );
        }
    }

    fn browser(&mut self, input: &Value) {
        let Ok(page) = serde_json::from_value::<desk_agent_protocol::browser_control::BrowserPageRef>(
            input["page"].clone(),
        ) else {
            return;
        };
        let history = &self.session.conversation;
        if crate::browser_model_ids::require_device_page(history, self.device, &page, self.now)
            .is_err()
        {
            return;
        }
        for m in history.iter().rev().filter(|m| self.device_result(m)) {
            let Some(result) = crate::agent_loop::verified_browser_result(m) else {
                continue;
            };
            if result.page != page {
                continue;
            }
            let mut fields = vec![];
            if let Some(snapshot) = result.snapshot.filter(|s| s.page == page) {
                for (i, field) in std::iter::once(input)
                    .chain(input["fields"].as_array().into_iter().flatten())
                    .enumerate()
                {
                    if let Some(e) = snapshot
                        .elements
                        .iter()
                        .find(|e| serde_json::to_value(e).ok().as_ref() == field.get("element"))
                    {
                        let mut item = json!({"position":i.max(1),"role":e.role});
                        if e.accessible_name.len() <= 128
                            && !e.accessible_name.is_empty()
                            && e.value.as_ref() != Some(&e.accessible_name)
                        {
                            item["name"] = json!(e.accessible_name);
                        }
                        fields.push(item);
                    }
                }
            }
            self.add(
                json!({"site":page.origin,"elements":fields}),
                &[&m.message_id],
                None,
                None,
                vec![],
            );
            return;
        }
    }

    fn device_result(&self, m: &ChatMessage) -> bool {
        let Some(call) = &m.tool_call_id else {
            return false;
        };
        m.data_envelope
            .as_ref()
            .and_then(|e| e.provenance.source_object_id.as_deref())
            == Some(&format!("{}:{call}", self.device))
    }

    fn document(&mut self, input: &Value) {
        let target = &input["target"];
        let preview = input["preview_id"].as_str();
        if target.is_null() && preview.is_none() {
            return;
        }
        let history = &self.session.conversation;
        let registry = crate::ai_agent::ai_agent_provider_registry();
        for m in history.iter().rev().filter(|m| self.device_result(m)) {
            if crate::result_model_ids::verified_call(history, m, self.now, &registry).is_none() {
                continue;
            }
            let Ok(body) = serde_json::from_str::<Value>(&m.text) else {
                continue;
            };
            if let Some(id) = preview {
                let p = &body["ReadContext"]["SpreadsheetMergePreview"];
                if p["preview_id"] == id
                    && let (Some(rows), Some(columns)) =
                        (p["rows"].as_array(), p["columns"].as_array())
                {
                    self.add(json!({"preview_rows":rows.len(),"columns":columns.len(),"truncated":p["truncated"]}), &[&m.message_id],None,None,vec![]);
                    return;
                }
            }
            if target.is_null() {
                continue;
            }
            let mut matched = false;
            crate::document_model_ids::visit_live_references(&body, &mut |r| {
                matched |= r == target
            });
            if matched
                && let Some(alias) = self.session.ui_references.projected_alias(target)
                && let Some(token) = target["token"].as_str()
            {
                let mut note = json!({"target":alias,"kind":target["object_kind"]});
                for field in ["sheet_name", "cell", "slide_number", "page_number"] {
                    if let Some(value) = input.get(field).filter(|v| v.is_string() || v.is_number())
                    {
                        note[field] = value.clone()
                    }
                }
                self.add(
                    note,
                    &[&m.message_id],
                    None,
                    None,
                    vec![(alias.into(), token.into())],
                );
                return;
            }
        }
    }
}

pub(super) fn select(
    candidate: &mut ApprovalReviewCandidate,
    session: &PersistedAgentSession,
    now: u64,
    goal: Option<&GoalRun>,
) {
    let tool = candidate.tool_name.as_str();
    let alias_for = |device: &str| {
        session
            .admitted_agent_request_targets()
            .unwrap_or_default()
            .iter()
            .find(|target| target.device_id == device)
            .map(|target| target.reference.as_str())
    };
    let (device, public, canonical, resources, proposal) = match &candidate.source {
        ApprovalSource::PermissionItem {
            request_id,
            item_id,
        } => {
            let Some(item) = session
                .permission_requests
                .iter()
                .find(|r| r.request_id == *request_id)
                .and_then(|r| r.items.iter().find(|i| i.item_id == *item_id))
            else {
                return;
            };
            let target = item.selected_device_target.as_ref();
            let proposal = crate::permission_tools::proposing_call(session, request_id)
                .map(|(i, _)| &session.conversation[i]);
            let command = item
                .command_confirmation
                .as_ref()
                .map(|c| c.target_device_id.as_str());
            let device = target
                .map(|t| t.device_id.as_str())
                .or(command)
                .unwrap_or(&session.device_id);
            let public = target
                .map(|t| t.target_ref.as_str())
                .or_else(|| command.and_then(alias_for));
            (
                device,
                public,
                item.canonical_input_json.as_deref(),
                item.resource_scope.as_slice(),
                proposal,
            )
        }
        ApprovalSource::ConcreteCall { call_id, .. } => {
            let target = session
                .admitted_agent_request_targets()
                .unwrap_or_default()
                .iter()
                .find(|t| t.device_id == candidate.device_id);
            let proposal = session
                .conversation
                .iter()
                .rev()
                .find(|m| m.tool_calls.iter().any(|c| c.id == *call_id));
            (
                candidate.device_id.as_str(),
                target.map(|t| t.reference.as_str()),
                Some(candidate.action_json.as_str()),
                &[][..],
                proposal,
            )
        }
        ApprovalSource::ScheduleProposal { .. } | ApprovalSource::DirectoryProposal { .. } => {
            let Ok(action) = serde_json::from_str::<Value>(&candidate.action_json) else {
                return;
            };
            let device = if matches!(candidate.source, ApprovalSource::DirectoryProposal { .. }) {
                &action["device_id"]
            } else {
                &action["schedule_proposal"]["target_device_id"]
            };
            let Some(id) = device.as_str().and_then(alias_for) else {
                return;
            };
            (candidate.device_id.as_str(), Some(id), None, &[][..], None)
        }
        _ => return,
    };
    let mut selection = Selection {
        session,
        device,
        now,
        links: LinkedEvidence::default(),
    };
    if let Some(id) = public
        && let Some(alias) = session.ui_references.device_alias_for_source(id)
    {
        selection.links.device = Some((id.into(), alias.into()));
    }
    if let Some(input) = canonical.and_then(|s| serde_json::from_str::<Value>(s).ok()) {
        if crate::application_batch::supports(tool)
            && candidate.input_kind != ApprovalInputKind::Scope
        {
            selection.desktop(&input);
        }
        if candidate.input_kind == ApprovalInputKind::ExactCall {
            selection.desktop_scope(tool, &input);
        }
        if crate::browser_model_ids::is_browser_tool(tool) {
            selection.browser(&input)
        }
        if (crate::file_handles::file_tool(tool)
            && !matches!(tool, "file_restore_changes" | "skill_materialize_bundle"))
            || tool == "browser_upload_file"
            || crate::provider_preflight::text_file::selection::supports(tool)
        {
            selection.files(tool, &input, resources);
        }
        if crate::document_model_ids::supports(tool) || input.get("preview_id").is_some() {
            selection.document(&input)
        }
    }
    if !selection.links.facts.is_empty() {
        selection.links.budget_sources = proposal
            .map(|m| m.message_id.clone())
            .into_iter()
            .chain(goal.map(|g| g.source_message_id.clone()))
            .collect();
    }
    candidate.context.linked = selection.links;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proposal_review::provenance::tests::{label, paused_session};

    fn object(kind: &str, token: &str) -> Value {
        json!({"object_kind":kind,"token":token,"snapshot_id":"generation"})
    }
    fn desktop() -> (PersistedAgentSession, Value) {
        let mut s = paused_session();
        s.conversation.truncate(1);
        let app = object("application", "app-native");
        let target = object("window", "window-native");
        let mut query = ChatMessage::agent_tool_calls(
            "query",
            "",
            vec![crate::chat::ToolCallRef {
                name: "desktop_inspect_ui".into(),
                id: "inspect".into(),
                arguments_json: json!({"root":app,"focused_only":true}).to_string(),
            }],
        );
        query.data_envelope = Some(label("query", "m"));
        let mut result = ChatMessage::tool_result(
            "result",
            "inspect",
            json!({"ReadContext":{"DesktopUiInspect":{
                "application_token":"app-native","nodes":[{"object_ref":app,"name":"Calendar"},
                {"object_ref":target,"role":"window","value":"private-title","is_protected":false}]
            }}})
            .to_string(),
        );
        let mut envelope = label("result", "m");
        envelope.provenance.source_object_id = Some("device:inspect".into());
        result.data_envelope = Some(envelope);
        s.conversation.extend([query, result]);
        s.ui_references.observe(&s.conversation).unwrap();
        (s, json!({"application":app,"target":target}))
    }

    fn selection(s: &PersistedAgentSession) -> Selection<'_> {
        Selection {
            session: s,
            device: "device",
            now: 1,
            links: Default::default(),
        }
    }
    #[test]
    fn target_only_evidence_does_not_require_a_synthetic_alias() {
        let (mut session, input) = desktop();
        let mut body: Value = serde_json::from_str(&session.conversation[2].text).unwrap();
        body["ReadContext"]["DesktopUiInspect"]["nodes"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        session.conversation[2].text = body.to_string();
        session.ui_references = Default::default();
        session
            .ui_references
            .observe(&session.conversation)
            .unwrap();
        let mut sel = selection(&session);
        sel.desktop(&input);
        let linked = sel.links;
        assert_eq!(json!(linked.observations())[0]["target"], "w1");
        linked.require_current(&session).unwrap();
        session.conversation[2].text.clear();
        assert!(linked.require_current(&session).is_err());
    }

    #[test]
    fn background_target_uses_original_focus_query_and_never_a_control_value() {
        let (mut s, input) = desktop();
        let mut sel = selection(&s);
        sel.desktop(&input);
        let linked = sel.links;
        let body = json!(linked.observations());
        assert_eq!(body[0]["name"], "Calendar");
        assert_eq!(body[1]["application"], body[0]["application"]);
        assert_eq!(body[2]["focused_only"], true);
        assert_eq!(body[1]["target"], "w1");
        assert!(!body.to_string().contains("private-title"));
        let frozen: LinkedEvidence =
            serde_json::from_str(&serde_json::to_string(&linked).unwrap()).unwrap();
        frozen.require_current(&s).unwrap();
        s.conversation[1].tool_calls[0].arguments_json = "{}".into();
        assert!(frozen.require_current(&s).is_err());
        let mut other = selection(&s);
        other.device = "other";
        other.desktop(&input);
        assert!(other.links.is_empty());
    }

    #[test]
    fn filtered_focus_is_linked_only_to_its_window_and_current_query() {
        let (mut s, input) = desktop();
        let mut raw: Value = serde_json::from_str(&s.conversation[2].text).unwrap();
        let ui = &mut raw["ReadContext"]["DesktopUiInspect"];
        let field = object("ui_element", "field");
        ui["application_state"] = "background".into();
        ui["focus_node"] = json!({"object_ref":field,"role":"AXTextField","focused":true,"text_selection":"range",
            "is_protected":false,"value":"never-export","location":{"window":input["target"]}});
        s.conversation[1].tool_calls[0].arguments_json =
            json!({"root":input["application"],"query":"date"}).to_string();
        s.conversation[2].text = raw.to_string();
        s.conversation[2].tool_ok = Some(true);
        s.ui_references = Default::default();
        s.ui_references.observe(&s.conversation).unwrap();
        let mut sel = selection(&s);
        sel.desktop(&input);
        let body = json!(sel.links.observations());
        assert_eq!(body[2]["focused_only"], false, "{body}");
        assert_eq!(body[2]["application_state"], "background");
        assert_eq!(
            body[2]["returned"][0]["observed_state"]["text_selection"],
            "range"
        );
        assert!(!body.to_string().contains("never-export"));
        sel.links.require_current(&s).unwrap();
        let links = sel.links;
        let mut target = selection(&s);
        target.desktop(&json!({"application":input["application"],"target":field}));
        assert_eq!(
            target.links.observations()[1]["observed_state"]["focused"],
            true
        );
        s.conversation[1].tool_calls[0].arguments_json = "{}".into();
        assert!(links.require_current(&s).is_err());
        raw["ReadContext"]["DesktopUiInspect"]["focus_node"]["location"]["window"] =
            object("window", "other-window");
        s.conversation[2].text = raw.to_string();
        let mut other = selection(&s);
        other.desktop(&input);
        assert!(
            !json!(other.links.observations())
                .to_string()
                .contains("text_selection")
        );
    }

    #[test]
    fn observed_state_is_bound_to_the_first_step_and_original_read() {
        let (mut s, mut input) = desktop();
        input["remaining_steps"] = json!([input.clone()]);
        let mut raw: Value = serde_json::from_str(&s.conversation[2].text).unwrap();
        let node = &mut raw["ReadContext"]["DesktopUiInspect"]["nodes"][1];
        node["focused"] = true.into();
        node["selected"] = false.into();
        s.conversation[2].text = raw.to_string();
        s.conversation[2].tool_ok = Some(true);
        let mut sel = selection(&s);
        sel.desktop(&input);
        let body = json!(sel.links.observations());
        assert_eq!(
            body[1]["observed_state"],
            json!({"focused":true, "selected":false})
        );
        assert_eq!(
            body[2]["returned"][0]["observed_state"],
            body[1]["observed_state"]
        );
        assert!(body[3].get("observed_state").is_none());
        assert!(!body.to_string().contains("private-title"));
        let frozen: LinkedEvidence = serde_json::from_value(json!(sel.links)).unwrap();
        frozen.require_current(&s).unwrap();
        s.conversation
            .push(ChatMessage::tool_result("later", "input", "done"));
        assert!(frozen.require_current(&s).is_err());
        let mut after = selection(&s);
        after.desktop(&input);
        assert!(after.links.observations()[1]["role"] == "window");
        assert!(
            !json!(after.links.observations())
                .to_string()
                .contains("observed_state")
        );
    }

    #[test]
    fn non_exportable_observation_never_adds_an_optional_dependency() {
        let (mut s, input) = desktop();
        s.conversation[2]
            .data_envelope
            .as_mut()
            .unwrap()
            .sensitivity = desk_agent_protocol::data_lineage::Sensitivity::Secret;
        let mut sel = selection(&s);
        sel.desktop(&input);
        assert!(sel.links.is_empty());
    }

    #[test]
    fn focus_survives_later_reads_of_the_same_window_but_not_input() {
        let (mut s, input) = desktop();
        let mut query = s.conversation[1].clone();
        query.message_id = "query-2".into();
        query.tool_calls[0].id = "follow-up".into();
        query.tool_calls[0].arguments_json = json!({"root":input["application"]}).to_string();
        let mut next = s.conversation[2].clone();
        next.message_id = "result-2".into();
        next.tool_call_id = Some("follow-up".into());
        next.data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_object_id = Some("device:follow-up".into());
        let mut catalog = query.clone();
        catalog.message_id = "catalog-query".into();
        catalog.tool_calls[0].name = "app_list".into();
        catalog.tool_calls[0].id = "list".into();
        catalog.tool_calls[0].arguments_json = "{}".into();
        let mut result = ChatMessage::tool_result("catalog-result", "list", "installed catalog");
        let mut envelope = label("catalog", "m");
        envelope.provenance.source_object_id = Some("device:list".into());
        result.data_envelope = Some(envelope);
        s.conversation.extend([query, next, catalog, result]);
        s.ui_references.observe(&s.conversation).unwrap();
        let mut selected = selection(&s);
        selected.desktop(&input);
        assert_eq!(
            selected.links.observations()[2]["returned"][0]["role"],
            "window"
        );
        assert!(selected.links.message_ids().any(|id| id == "query"));
        assert!(selected.links.message_ids().any(|id| id == "result-2"));
        assert!(
            !selected
                .links
                .message_ids()
                .any(|id| id.starts_with("catalog"))
        );
        s.conversation
            .push(ChatMessage::tool_result("changed", "input", "done"));
        let mut selected = selection(&s);
        selected.desktop(&input);
        assert_eq!(selected.links.observations().len(), 2);
    }

    #[test]
    fn focus_requires_an_uninterrupted_observation_and_counts_the_entire_batch() {
        let (mut s, input) = desktop();
        s.conversation[1].tool_calls.push(crate::chat::ToolCallRef {
            name: "other".into(),
            id: "large".into(),
            arguments_json: "x".repeat(MAX_APPROVAL_CONTEXT_BYTES),
        });
        let mut sel = selection(&s);
        sel.desktop(&input);
        let mut candidate = super::super::tests::candidate();
        candidate.context.linked = sel.links;
        assert!(!candidate.context.linked.fits(&candidate, &s));
        fit_review_context(&mut candidate, &s, MAX_APPROVAL_CONTEXT_BYTES).unwrap();
        assert!(
            !json!(candidate.context.linked.observations())
                .to_string()
                .contains("focused_only")
        );
        s.conversation
            .push(ChatMessage::tool_result("changed", "input", "done"));
        let mut after = selection(&s);
        after.desktop(&input);
        assert!(
            !json!(after.links.observations())
                .to_string()
                .contains("focused_only")
        );
    }

    #[test]
    fn destination_is_selected_by_original_grant_and_not_by_position() {
        let mut s = paused_session();
        let dest: ObjectRef = serde_json::from_value(object("directory", "dest")).unwrap();
        crate::file_scope::approve_for_test(&mut s, "device", "dest", dest.clone());
        let mut scope = crate::capability_grant::fresh_object_resource_scope(&[dest]);
        scope.push("source".into());
        for _ in 0..2 {
            let mut sel = selection(&s);
            sel.files("document_convert", &json!({}), &scope);
            assert_eq!(
                sel.links.observations()[0]["output_directory"],
                "/work/dest"
            );
            scope.reverse();
        }
        let mut sel = selection(&s);
        sel.files("document_convert", &json!({}), &["other".into()]);
        assert!(sel.links.is_empty());
    }
    #[test]
    fn browser_site_requires_the_same_device_and_document_revision() {
        use crate::browser_model_ids::tests::{page_receipt, test_page};
        let mut s = paused_session();
        let mut page = test_page();
        s.conversation.push(page_receipt("device", &page, "tab"));
        let mut sel = selection(&s);
        sel.browser(&json!({"page":page}));
        assert_eq!(
            sel.links.observations()[0]["site"]["host_ascii"],
            "example.com"
        );
        page.document_revision += 1;
        let mut sel = selection(&s);
        sel.browser(&json!({"page":page}));
        assert!(sel.links.is_empty());
    }
}
