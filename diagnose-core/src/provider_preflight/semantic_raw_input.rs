//! Closed raw-input fallback and exact authority shared by both orchestrators.

use super::*;
use desk_agent_protocol::computer_use::RawInputAction;

fn unavailable() -> AgentError {
    error(
        AgentErrorKind::PermissionDenied,
        "raw-input fallback or original application reference is unavailable",
        false,
        true,
    )
}

pub fn raw_input_from_call(call: &ToolCall) -> Result<(ObjectRef, RawInputAction), AgentError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        target: ObjectRef,
        action: RawInputAction,
    }
    if call.name != crate::ai_agent::EXECUTE_CONFIRMED_RAW_INPUT_TOOL
        || call.arguments_json.len() > 64 * 1024
    {
        return Err(unavailable());
    }
    let input: Input = serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    if input.target.object_kind != ObjectKind::Application
        || input.target.token.trim().is_empty()
        || input.target.snapshot_id.trim().is_empty()
        || input.action.validate().is_err()
    {
        return Err(unavailable());
    }
    Ok((input.target, input.action))
}

/// Parsing does not establish native application ownership or screen freshness.
/// The original edge must still resolve the opaque reference and re-observe the
/// foreground application, selected display and DPI immediately before input.
pub struct RawInputCallPreflight {
    target: ObjectRef,
    action: RawInputAction,
    capability: CapabilityDescriptor,
    provider_id: String,
    surface: ProductSurface,
    canonical_input_json: String,
    canonical_input_digest_sha256: String,
    resource_scope: Vec<String>,
    operation_scope: Vec<String>,
    risk_tier: CapabilityRiskTier,
    valid_until_unix_ms: u64,
}

impl RawInputCallPreflight {
    pub fn build(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        let capability = registry
            .capability_for_tool(&call.name)
            .ok_or_else(unavailable)?;
        let provider = registry
            .provider_for_capability(&capability.wire.capability_id)
            .ok_or_else(unavailable)?;
        if !matches!(
            surface,
            ProductSurface::OssPersonalOwner | ProductSurface::ManagerPersonalOwner
        ) || !capability.wire.surfaces.contains(&surface)
            || capability.required_capability != Capability::DesktopInputFallbackConfirmed
            || capability.wire.authorization_hint.resources
                != [AuthorizationResourceKind::FreshObjectReference]
            || call.arguments_json.len() > capability.wire.limits.max_input_bytes as usize
        {
            return Err(unavailable());
        }
        let (target, action) = raw_input_from_call(call)?;
        if now_unix_ms == 0 {
            return Err(unavailable());
        }
        // Object identity has no deadline; grant and dispatch leases still bound execution.
        let expiry = u64::MAX;
        let canonical_input_json = canonical_tool_permission_input_json(
            &call.name,
            serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?,
        )
        .map_err(|_| unavailable())?;
        let canonical_input_digest_sha256 =
            format!("{:x}", Sha256::digest(canonical_input_json.as_bytes()));
        let operation_scope = canonical_compiled_scope(
            &capability.wire.authorization_hint.resources,
            capability.wire.effect,
        )
        .ok_or_else(unavailable)?
        .operations;
        Ok(Self {
            resource_scope: fresh_object_resource_scope(std::slice::from_ref(&target)),
            target,
            action,
            capability: capability.clone(),
            provider_id: provider.wire.provider_id.clone(),
            surface,
            canonical_input_json,
            canonical_input_digest_sha256,
            operation_scope,
            risk_tier: classify_provider_call(capability, call)?,
            valid_until_unix_ms: expiry,
        })
    }

    pub fn from_history(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        call: &ToolCall,
        history: &[crate::chat::ChatMessage],
        device_os: &str,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        let preflight = Self::build(registry, surface, call, now_unix_ms)?;
        if device_os == "macos" {
            let obs_id = preflight
                .action
                .observation_id
                .as_deref()
                .ok_or_else(unavailable)?;
            verify_raw_input_screen_observation(
                history,
                obs_id,
                &preflight.action.screen,
                now_unix_ms,
            )?;
        } else if let Some(obs_id) = preflight.action.observation_id.as_deref() {
            verify_raw_input_screen_observation(
                history,
                obs_id,
                &preflight.action.screen,
                now_unix_ms,
            )?;
        }
        Ok(preflight)
    }

    pub fn target(&self) -> &ObjectRef {
        &self.target
    }
    pub fn action(&self) -> &RawInputAction {
        &self.action
    }
    pub fn canonical_input_json(&self) -> &str {
        &self.canonical_input_json
    }
    pub fn required_capability(&self) -> Capability {
        self.capability.required_capability
    }
    pub fn valid_until_unix_ms(&self) -> u64 {
        self.valid_until_unix_ms
    }

    pub fn grant_call<'a>(
        &'a self,
        subject: &'a ProviderCallSubject<'_>,
    ) -> Result<CapabilityGrantCall<'a>, AgentError> {
        crate::agent_policy::require_current_policy(subject.policy_revision)?;
        if subject.readiness_revision == 0
            || subject.now_unix_ms == 0
            || subject.now_unix_ms >= self.valid_until_unix_ms
            || [subject.actor_id, subject.run_id, subject.target_device_id]
                .iter()
                .any(|id| id.trim().is_empty())
        {
            return Err(unavailable());
        }
        Ok(CapabilityGrantCall {
            actor_id: subject.actor_id,
            run_id: subject.run_id,
            input_revision: subject.input_revision,
            surface: self.surface,
            target_device_id: subject.target_device_id,
            target_session_id: None,
            provider_id: &self.provider_id,
            capability_id: &self.capability.wire.capability_id,
            tool_name: &self.capability.wire.tool_name,
            tool_schema_version: self.capability.wire.input_schema_version,
            effect: self.capability.wire.effect,
            risk_tier: self.risk_tier,
            resource_scope: &self.resource_scope,
            operation_scope: &self.operation_scope,
            export_destinations: &[],
            envelope_ids: &[],
            canonical_input_digest_sha256: &self.canonical_input_digest_sha256,
            byte_count: self.canonical_input_json.len() as u64,
            item_count: 1,
            policy_revision: subject.policy_revision,
            readiness_revision: subject.readiness_revision,
            now_unix_ms: subject.now_unix_ms,
        })
    }
}

fn verify_raw_input_screen_observation(
    history: &[crate::chat::ChatMessage],
    observation_id: &str,
    screen: &desk_agent_protocol::computer_use::RawInputScreenContext,
    now_unix_ms: u64,
) -> Result<(), AgentError> {
    use crate::chat::ChatRole;
    if observation_id.trim().is_empty() || observation_id.len() > 128 || now_unix_ms == 0 {
        return Err(unavailable());
    }
    let mut matched = None;
    for message in history.iter().rev() {
        if !matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput) {
            continue;
        }
        let Some(call_id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let mut calls = history
            .iter()
            .filter(|m| m.role == ChatRole::Assistant)
            .flat_map(|m| &m.tool_calls)
            .filter(|call| call.id == call_id);
        let Some(call) = calls.next() else {
            continue;
        };
        if call.name != crate::tool_names::READ_CURRENT_SCREEN || calls.next().is_some() {
            continue;
        }
        let Some(envelope) = &message.data_envelope else {
            continue;
        };
        if envelope.validate().is_err()
            || crate::model_egress::envelope_expires_by(envelope, now_unix_ms)
            || envelope.provenance.source_tool_name != crate::tool_names::READ_CURRENT_SCREEN
            || envelope.provenance.source_provider_id != crate::ai_agent::CURRENT_SCREEN_PROVIDER_ID
            || !crate::model_egress::message_content_bytes(message)
                .is_ok_and(|bytes| bytes.len() as u64 == envelope.content.size_bytes())
        {
            continue;
        }
        let Ok(value) = crate::image_input::structured_tool_result(&message.text) else {
            continue;
        };
        let Some(value) = value.pointer("/ReadContext/ScreenCaptureCurrent") else {
            continue;
        };
        let Ok(output) =
            serde_json::from_value::<desk_agent_protocol::ScreenCaptureOutput>(value.clone())
        else {
            continue;
        };
        if output.truncated || output.window.is_some() {
            continue;
        }
        let Some(observation) = output.frame_observation.as_ref() else {
            continue;
        };
        if observation.observation_id != observation_id {
            continue;
        }
        if output.display != screen.display
            || output.width != screen.width
            || output.height != screen.height
            || output.dpi_x != screen.dpi_x
            || output.dpi_y != screen.dpi_y
        {
            return Err(unavailable());
        }
        if let Some(prev) = &matched {
            if prev != &output {
                return Err(unavailable());
            }
        } else {
            matched = Some(output);
        }
    }
    matched.map(|_| ()).ok_or_else(unavailable)
}

#[cfg(test)]
mod tests;
