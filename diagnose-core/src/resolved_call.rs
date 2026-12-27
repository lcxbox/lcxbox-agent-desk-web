//! A resolved call stays attached to the proposal that produced it.
use crate::{
    chat::{ChatRole, ToolCall, ToolCallRef},
    session::PersistedAgentSession,
    ui_model_ids::{ResolutionFailure, resolve_routed},
};
use desk_agent_protocol::{AgentError, data_lineage::DataEnvelope};
use serde::{Deserialize, Serialize};
use std::{ops::Deref, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionProposal {
    message_id: String,
    call_id: String,
    envelope_id: String,
    member_generation: Option<u64>,
}

fn invalid() -> AgentError {
    crate::subagent::invalid("The issued device action is unavailable")
}

fn issued<'a>(
    session: &'a PersistedAgentSession,
    message_id: &str,
    call_id: &str,
    name: &str,
) -> Result<(&'a ToolCallRef, Option<&'a DataEnvelope>), AgentError> {
    let mut matches = session
        .conversation
        .iter()
        .filter(|m| m.role == ChatRole::Assistant)
        .flat_map(|m| {
            m.tool_calls
                .iter()
                .filter(|c| c.id == call_id)
                .map(move |c| (m, c))
        });
    let (message, original) = matches.next().ok_or_else(invalid)?;
    if matches.next().is_some() || message.message_id != message_id || original.name != name {
        return Err(invalid());
    }
    Ok((original, message.data_envelope.as_ref()))
}

impl ActionProposal {
    pub fn admits_target(&self, session: &PersistedAgentSession, device: &str) -> bool {
        session.admits_agent_device(device)
            && session.agent_request_device_generation(device) == self.member_generation
    }

    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    pub fn parent<'a>(
        &self,
        session: &'a PersistedAgentSession,
        name: &str,
    ) -> Result<&'a DataEnvelope, AgentError> {
        let (_, parent) = issued(session, &self.message_id, &self.call_id, name)?;
        parent
            .filter(|p| p.envelope_id == self.envelope_id)
            .ok_or_else(invalid)
    }
}

struct Source {
    proposal: ActionProposal,
    conversation_id: String,
    device_id: String,
    arguments_json: String,
}

/// Only forward resolution may attach a proposal. Routing can remove a selector
/// but cannot substitute another native payload or another proposal.
#[derive(Clone)]
pub struct ResolvedCall {
    call: ToolCall,
    source: Option<Arc<Source>>,
}

impl Deref for ResolvedCall {
    type Target = ToolCall;
    fn deref(&self) -> &Self::Target {
        &self.call
    }
}

pub fn requires_proposal(name: &str) -> bool {
    crate::ai_agent::ai_agent_provider_registry_ref()
        .capability_for_tool(name)
        .is_some_and(crate::request_devices::selected_action_descriptor)
}

impl ResolvedCall {
    pub(crate) fn plain(call: ToolCall) -> Self {
        Self { call, source: None }
    }

    pub(crate) fn resolve<'a>(
        original: &ToolCall,
        session: &'a PersistedAgentSession,
        message_id: &str,
        now: u64,
        released_restore: Option<&str>,
    ) -> Result<Self, ResolutionFailure<'a>> {
        if !requires_proposal(&original.name) {
            return resolve_routed(original, session, now).map(|(call, _)| Self::plain(call));
        }
        let (accepted, parent) = issued(session, message_id, &original.id, &original.name)?;
        if accepted.arguments_json != original.arguments_json {
            return Err(invalid().into());
        }
        let (call, selected) = if let Some(request) = released_restore {
            let call =
                crate::agent_loop::released_dispatch::released_restore(session, request, original)?;
            let device = crate::request_devices::selected_action_device(session, &call)?;
            (call, device)
        } else {
            resolve_routed(original, session, now)?
        };
        let device_id = selected.unwrap_or_else(|| session.device_id.clone());
        let source = Source {
            proposal: ActionProposal {
                message_id: message_id.into(),
                call_id: original.id.clone(),
                member_generation: session.agent_request_device_generation(&device_id),
                envelope_id: parent.map(|p| p.envelope_id.clone()).unwrap_or_default(),
            },
            conversation_id: session.conversation_id.clone(),
            device_id,
            arguments_json: original.arguments_json.clone(),
        };
        Ok(Self {
            call,
            source: Some(Arc::new(source)),
        })
    }

    /// Check the page at the locked preparation snapshot, before reserving a grant.
    pub fn require_observed_page(
        &self,
        session: &PersistedAgentSession,
        device: &str,
        now_ms: u64,
    ) -> Result<(), AgentError> {
        if crate::browser_model_ids::is_browser_tool(&self.name) {
            let request = crate::provider_preflight::browser_action_from_call(self, &self.id)?;
            crate::provider_preflight::require_browser_device_page(
                &request, session, device, now_ms,
            )?;
        }
        Ok(())
    }

    pub fn non_action(call: &ToolCall) -> Result<Self, AgentError> {
        if requires_proposal(&call.name) {
            return Err(invalid());
        }
        Ok(Self::plain(call.clone()))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn verified_proposal(
        &self,
        session: &PersistedAgentSession,
        device: &str,
    ) -> Result<ActionProposal, AgentError> {
        let parent = self.verify(session, device)?;
        if self.source.is_none() {
            let message = session
                .conversation
                .iter()
                .find(|m| m.tool_calls.iter().any(|c| c.id == self.id))
                .ok_or_else(invalid)?;
            return Ok(ActionProposal {
                message_id: message.message_id.clone(),
                call_id: self.id.clone(),
                envelope_id: parent.envelope_id.clone(),
                member_generation: session.agent_request_device_generation(device),
            });
        }
        self.proposal().cloned().ok_or_else(invalid)
    }

    pub fn split_device(&self) -> Result<(String, Self), AgentError> {
        let (target, call) = crate::request_devices::split_device_call(self)?;
        Ok((
            target,
            Self {
                call,
                source: self.source.clone(),
            },
        ))
    }

    pub fn device_id(&self) -> Option<&str> {
        self.source.as_ref().map(|s| s.device_id.as_str())
    }

    pub fn proposal(&self) -> Option<&ActionProposal> {
        self.source.as_ref().map(|s| &s.proposal)
    }

    pub(crate) fn verify<'a>(
        &self,
        session: &'a PersistedAgentSession,
        device: &str,
    ) -> Result<&'a DataEnvelope, AgentError> {
        #[cfg(any(test, feature = "test-support"))]
        if self.source.is_none() {
            let message = session
                .conversation
                .iter()
                .find(|m| m.tool_calls.iter().any(|c| c.id == self.id))
                .ok_or_else(invalid)?;
            let (record, parent) = issued(session, &message.message_id, &self.id, &self.name)?;
            let mut args: serde_json::Value =
                serde_json::from_str(&record.arguments_json).map_err(|_| invalid())?;
            let target = match args
                .as_object_mut()
                .and_then(|obj| obj.remove("target_ref"))
            {
                Some(id) => session
                    .agent_request_device(id.as_str().ok_or_else(invalid)?)
                    .ok_or_else(invalid)?
                    .device_id
                    .as_str(),
                None => session
                    .single_agent_request_target()
                    .map_or(session.device_id.as_str(), |t| t.device_id.as_str()),
            };
            if target != device
                || args
                    != serde_json::from_str::<serde_json::Value>(&self.arguments_json)
                        .map_err(|_| invalid())?
            {
                return Err(invalid());
            }
            return parent.ok_or_else(invalid);
        }
        let source = self.source.as_ref().ok_or_else(invalid)?;
        let (accepted, parent) =
            issued(session, &source.proposal.message_id, &self.id, &self.name)?;
        if source.conversation_id != session.conversation_id
            || source.device_id != device
            || !source.proposal.admits_target(session, device)
            || source.arguments_json != accepted.arguments_json
            || crate::request_devices::has_device_selector(self)
        {
            return Err(invalid());
        }
        parent
            .filter(|p| p.envelope_id == source.proposal.envelope_id)
            .ok_or_else(invalid)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn resolve_fixture(
        original: &ToolCall,
        session: &PersistedAgentSession,
        message_id: &str,
        now: u64,
    ) -> Result<Self, AgentError> {
        Self::resolve(original, session, message_id, now, None).map_err(|failure| failure.error)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture(call: &ToolCall) -> Self {
        Self::plain(call.clone())
    }
}

fn action_digest(input: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

impl crate::session::AwaitingPermission {
    pub(crate) fn item_id<'a>(&'a self, request: &str, call_id: &'a str) -> &'a str {
        if self.request_id == request && self.tool_call_id == call_id {
            self.equivalent_item_id.as_deref().unwrap_or(call_id)
        } else {
            call_id
        }
    }

    pub(crate) fn bind_action(
        &mut self,
        session: &PersistedAgentSession,
        request: &crate::dynamic_run::PermissionRequest,
        call: &ToolCall,
    ) -> Result<(), AgentError> {
        if !requires_proposal(&call.name) {
            return Ok(());
        }
        let id = self.item_id(&request.request_id, &call.id);
        let item = request
            .items
            .iter()
            .find(|item| item.item_id == id && item.tool_name == call.name)
            .ok_or_else(invalid)?;
        let device_id = crate::request_devices::selected_action_device(session, call)?
            .unwrap_or_else(|| session.device_id.clone());
        if item
            .selected_device_target
            .as_ref()
            .is_some_and(|t| t.device_id != device_id)
        {
            return Err(invalid());
        }
        let canonical =
            crate::request_devices::native_canonical_input(&call.name, &call.arguments_json)
                .ok_or_else(invalid)?;
        let input_digest = (item.canonical_input_json.as_deref() != Some(&canonical))
            .then(|| action_digest(&canonical));
        self.actions.push(crate::session::PausedAction {
            call_id: call.id.clone(),
            member_generation: session.agent_request_device_generation(&device_id),
            device_id,
            input_digest,
        });
        Ok(())
    }

    pub(crate) fn covers(
        &self,
        session: &PersistedAgentSession,
        request_id: &str,
        call: &ResolvedCall,
    ) -> bool {
        let Some(device) = call.device_id() else {
            return true;
        };
        let Some(action) = self.actions.iter().find(|a| {
            a.call_id == call.id
                && a.device_id == device
                && a.member_generation == session.agent_request_device_generation(device)
        }) else {
            return false;
        };
        let Some(request) = session
            .permission_requests
            .iter()
            .find(|r| r.request_id == request_id)
        else {
            return false;
        };
        let Some(item) = request
            .items
            .iter()
            .find(|i| i.item_id == self.item_id(request_id, &call.id) && i.tool_name == call.name)
        else {
            return false;
        };
        if item
            .selected_device_target
            .as_ref()
            .is_some_and(|t| t.device_id != device)
        {
            return false;
        }
        let Some(canonical) =
            crate::request_devices::native_canonical_input(&call.name, &call.arguments_json)
        else {
            return false;
        };
        match &action.input_digest {
            None => item.canonical_input_json.as_deref() == Some(&canonical),
            Some(digest) => action_digest(&canonical) == *digest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::browser_control::{
        BROWSER_CONTROL_SCHEMA_VERSION, BrowserAdapterRef, BrowserEngineKind, BrowserOrigin,
        BrowserOriginKind, BrowserPageRef,
    };

    #[test]
    fn require_observed_page_checks_browser_navigate_with_page_and_allows_open_page() {
        let session = PersistedAgentSession::new(
            "conv",
            "owner",
            "device-1",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-26T00:00:00Z",
        );
        let origin = BrowserOrigin {
            kind: BrowserOriginKind::Https,
            host_ascii: "example.com".into(),
            port: 443,
        };
        let open_call = ResolvedCall::fixture(&ToolCall {
            id: "open".into(),
            name: crate::tool_names::BROWSER_NAVIGATE.into(),
            arguments_json: serde_json::json!({
                "target": {
                    "url": "https://example.com/",
                    "origin": origin,
                }
            })
            .to_string(),
        });
        assert!(
            open_call
                .require_observed_page(&session, "device-1", 1_000)
                .is_ok()
        );

        let stale_page = BrowserPageRef {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            adapter: BrowserAdapterRef {
                engine: BrowserEngineKind::ChromeExtension,
                device_id: "device-other".into(),
                os_session_id: "session-1".into(),
                browser_major_version: 151,
                browser_version: "151.0.0.0".into(),
                adapter_id: "lcxbox-browser-extension".into(),
                adapter_version: "0.1.0".into(),
                profile_incarnation: "profile-1".into(),
                connection_revision: 1,
            },
            page_id: "stale-page".into(),
            page_incarnation: "doc-1".into(),
            origin: origin.clone(),
            document_revision: 1,
            url_sha256: "b".repeat(64),
            observed_at_unix_ms: 100,
        };
        let navigate_call = ResolvedCall::fixture(&ToolCall {
            id: "nav".into(),
            name: crate::tool_names::BROWSER_NAVIGATE.into(),
            arguments_json: serde_json::json!({
                "page": stale_page,
                "target": {
                    "url": "https://example.com/next",
                    "origin": origin,
                }
            })
            .to_string(),
        });
        assert!(
            navigate_call
                .require_observed_page(&session, "device-1", 1_000)
                .is_err()
        );
    }
}
