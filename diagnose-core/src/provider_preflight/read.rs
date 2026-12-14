//! Derived authority for bounded device reads, never a grant or send permit.

use super::*;
use crate::input_read_context::object_read::{ObjectReadBinding, requires_objects};
use desk_agent_protocol::{
    capability_provider::{CapabilityEffect, ExecutionLocality},
    data_lineage::DestinationIdentity,
};

pub mod limits;

pub struct ReadCallPreflight {
    capability: CapabilityDescriptor,
    provider_id: String,
    surface: ProductSurface,
    canonical_input_digest_sha256: String,
    root_count: u32,
    resource_scope: Vec<String>,
    operation_scope: Vec<String>,
    export_destinations: Vec<DestinationIdentity>,
    risk_tier: CapabilityRiskTier,
    valid_until_unix_ms: u64,
}

impl ReadCallPreflight {
    pub fn build_file_result(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        call: &ToolCall,
        binding: &ObjectReadBinding<'_>,
        session: &crate::session::PersistedAgentSession,
    ) -> Result<Self, AgentError> {
        binding.original.validate()?;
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
            || call.id.is_empty()
            || call.id.len() > 512
            || !(binding.original.tool_names.contains(&call.name)
                || (session.has_admitted_agent_input()
                    && crate::request_devices::selected_read_descriptor(capability)))
            || call.arguments_json.len() > capability.wire.limits.max_input_bytes as usize
        {
            return Err(unavailable());
        }
        let result = super::text_file::ResultFileRead::build_for_device(
            session,
            binding.device_id,
            call,
            binding.destination,
            binding.now_unix_ms,
        )?;
        let canonical = canonical_tool_permission_input_json(
            &call.name,
            serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?,
        )
        .map_err(|_| unavailable())?;
        let compiled = canonical_compiled_scope(
            &capability.wire.authorization_hint.resources,
            capability.wire.effect,
        )
        .ok_or_else(unavailable)?;
        Ok(Self {
            capability: capability.clone(),
            provider_id: provider.wire.provider_id.clone(),
            surface,
            canonical_input_digest_sha256: format!("{:x}", Sha256::digest(canonical.as_bytes())),
            root_count: result.files().len() as u32,
            resource_scope: result.resource_scope(),
            operation_scope: compiled.operations,
            export_destinations: vec![],
            risk_tier: classify_provider_call(capability, call)?,
            valid_until_unix_ms: result.valid_until_unix_ms,
        })
    }
    /// The original binding is loaded from the accepted input. The runtime must
    /// independently verify current owner, input, lease, model and readiness.
    pub fn build(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        call: &ToolCall,
        binding: &ObjectReadBinding<'_>,
    ) -> Result<Self, AgentError> {
        Self::build_edge(registry, surface, call, binding, false)
    }

    /// Derive read bounds after the host has verified an exact selected device
    /// against the immutable personal input. Selection never grants elevated reads.
    pub fn build_selected_device(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        call: &ToolCall,
        binding: &ObjectReadBinding<'_>,
    ) -> Result<Self, AgentError> {
        let descriptor = registry
            .capability_for_tool(&call.name)
            .ok_or_else(unavailable)?;
        if !crate::request_devices::selected_read_descriptor(descriptor) {
            return Err(unavailable());
        }
        Self::build_edge(registry, surface, call, binding, true)
    }

    fn build_edge(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        call: &ToolCall,
        binding: &ObjectReadBinding<'_>,
        selected_device: bool,
    ) -> Result<Self, AgentError> {
        binding.original.validate()?;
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
            || crate::file_model_input::is_read(&call.name)
            || capability.wire.execution_locality != ExecutionLocality::Edge
            || !matches!(
                capability.wire.effect,
                CapabilityEffect::ReadDevice
                    | CapabilityEffect::ReadFile
                    | CapabilityEffect::CaptureScreen
            )
            // Desktop reads may be selected by a later owner decision. This
            // preflight derives bounds only; the runtime must consume the R1
            // grant before dispatch, even when no object was attached.
            || (!selected_device && !binding.original.tool_names.contains(&call.name)
                && !crate::ai_agent::is_requestable_desktop_read(&call.name))
            || call.id.trim().is_empty()
            || call.id.len() > 512
            || call.arguments_json.len() > capability.wire.limits.max_input_bytes as usize
        {
            return Err(unavailable());
        }
        let (cap, mut operation) = build_read_operation(call)?;
        crate::observation_policy::require_device_observation(cap)?;
        if cap != capability.required_capability {
            return Err(unavailable());
        }
        let input = serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
        let canonical = if selected_device {
            crate::request_devices::canonical_selected_read_input(&call.name, input)
        } else {
            canonical_tool_permission_input_json(&call.name, input)
        }
        .map_err(|_| unavailable())?;
        if canonical.len() > capability.wire.limits.max_input_bytes as usize {
            return Err(unavailable());
        }
        let mut scope = canonical_compiled_scope(
            &capability.wire.authorization_hint.resources,
            capability.wire.effect,
        )
        .ok_or_else(unavailable)?;
        if crate::permission_tools::desktop_wait(&call.name, &call.arguments_json) {
            scope.operations = vec![crate::permission_tools::UI_WAIT_OPERATION.into()];
        }
        let mut deadline = binding
            .now_unix_ms
            .checked_add(120_000)
            .ok_or_else(unavailable)?;
        if let Some(expiry) = &binding.original.expires_at {
            deadline = deadline.min(
                desk_utils::datetime::parse_rfc3339(expiry)
                    .ok()
                    .and_then(|d| u64::try_from(desk_utils::datetime::unix_millis(d)).ok())
                    .ok_or_else(unavailable)?,
            );
        }
        let mut root_count = 1;
        if requires_objects(&call.name) {
            binding.bind(call, &mut operation)?;
            deadline = deadline.min(binding.expiry(call)?);
            let refs = if crate::input_read_context::live_read::target_kind(&call.name).is_some() {
                vec![
                    crate::input_read_context::live_read::target(
                        binding.original,
                        binding.device_id,
                        &call.name,
                        binding.now_unix_ms,
                    )?
                    .object_ref
                    .clone(),
                ]
            } else {
                binding
                    .selected(call)?
                    .iter()
                    .map(|object| {
                        serde_json::from_str::<ObjectRef>(&object.object_ref.opaque_token)
                            .map_err(|_| unavailable())
                    })
                    .collect::<Result<Vec<_>, _>>()?
            };
            root_count = u32::try_from(refs.len()).map_err(|_| unavailable())?;
            scope.resources = fresh_object_resource_scope(&refs);
        } else if capability.wire.authorization_hint.resources
            != [AuthorizationResourceKind::TargetDevice]
        {
            return Err(unavailable());
        }
        if binding.now_unix_ms == 0 || deadline <= binding.now_unix_ms {
            return Err(unavailable());
        }
        Ok(Self {
            capability: capability.clone(),
            provider_id: provider.wire.provider_id.clone(),
            surface,
            canonical_input_digest_sha256: format!("{:x}", Sha256::digest(canonical.as_bytes())),
            root_count,
            resource_scope: scope.resources,
            operation_scope: scope.operations,
            export_destinations: Vec::new(),
            risk_tier: classify_provider_call(capability, call)?,
            valid_until_unix_ms: deadline,
        })
    }

    /// Central Web Research has no edge object or device readiness. Each call
    /// binds its original selection and exact input; fetch authority is scoped
    /// to a host, while search queries retain owner-message provenance.
    pub fn build_central_web(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        call: &ToolCall,
        binding: &ObjectReadBinding<'_>,
        current_user_message: &str,
    ) -> Result<Self, AgentError> {
        binding.original.validate()?;
        crate::web_research::validate_exact_call(call, current_user_message)?;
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
            || capability.wire.execution_locality != ExecutionLocality::Central
            || !matches!(
                capability.wire.effect,
                CapabilityEffect::ReadExternal | CapabilityEffect::ExportData
            )
            || !binding.original.tool_names.contains(&call.name)
            || call.id.trim().is_empty()
            || call.id.len() > 512
            || call.arguments_json.len() > capability.wire.limits.max_input_bytes as usize
        {
            return Err(unavailable());
        }
        let canonical = canonical_tool_permission_input_json(
            &call.name,
            serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?,
        )
        .map_err(|_| unavailable())?;
        if canonical.len() > capability.wire.limits.max_input_bytes as usize {
            return Err(unavailable());
        }
        let canonical_input_digest_sha256 = format!("{:x}", Sha256::digest(canonical.as_bytes()));
        let mut scope = canonical_compiled_scope(
            &capability.wire.authorization_hint.resources,
            capability.wire.effect,
        )
        .ok_or_else(unavailable)?;
        let (root_count, export_destinations) = match call.name.as_str() {
            crate::web_research::WEB_FETCH_TOOL_NAME => {
                scope.resources =
                    crate::web_research::validate_fetch_arguments(call)?.resource_scope();
                (1, Vec::new())
            }
            crate::web_research::WEB_SEARCH_TOOL_NAME => {
                let search = registry.web_search_binding().ok_or_else(unavailable)?;
                scope.resources = search.resource_scope(&canonical_input_digest_sha256);
                (
                    u32::from(
                        crate::web_research::validate_search_call(call, current_user_message)?
                            .max_results(),
                    ),
                    vec![search.destination()?],
                )
            }
            _ => return Err(unavailable()),
        };
        let mut deadline = binding
            .now_unix_ms
            .checked_add(120_000)
            .ok_or_else(unavailable)?;
        if let Some(expiry) = &binding.original.expires_at {
            deadline = deadline.min(
                desk_utils::datetime::parse_rfc3339(expiry)
                    .ok()
                    .and_then(|date| u64::try_from(desk_utils::datetime::unix_millis(date)).ok())
                    .ok_or_else(unavailable)?,
            );
        }
        if binding.now_unix_ms == 0 || deadline <= binding.now_unix_ms {
            return Err(unavailable());
        }
        Ok(Self {
            capability: capability.clone(),
            provider_id: provider.wire.provider_id.clone(),
            surface,
            canonical_input_digest_sha256,
            root_count,
            resource_scope: scope.resources,
            operation_scope: scope.operations,
            export_destinations,
            risk_tier: classify_provider_call(capability, call)?,
            valid_until_unix_ms: deadline,
        })
    }

    pub fn valid_until_unix_ms(&self) -> u64 {
        self.valid_until_unix_ms
    }

    pub fn resource_scope(&self) -> &[String] {
        &self.resource_scope
    }

    pub fn output_limits(&self) -> desk_agent_protocol::capability_grant::CapabilityGrantLimits {
        limits::descriptor_limits(&self.capability)
    }

    pub fn root_count(&self) -> u32 {
        self.root_count
    }

    pub fn grant_call<'a>(
        &'a self,
        subject: &'a ProviderCallSubject<'_>,
    ) -> Result<CapabilityGrantCall<'a>, AgentError> {
        crate::agent_policy::require_current_policy(subject.policy_revision)?;
        if subject.readiness_revision == 0
            || subject.now_unix_ms == 0
            || subject.now_unix_ms >= self.valid_until_unix_ms
            || [subject.actor_id, subject.run_id]
                .iter()
                .any(|id| id.trim().is_empty())
            || (subject.target_device_id.trim().is_empty()
                && !(subject.target_device_id.is_empty()
                    && self.capability.wire.execution_locality == ExecutionLocality::Central
                    && crate::web_research::is_web_tool(&self.capability.wire.tool_name)))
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
            export_destinations: &self.export_destinations,
            envelope_ids: &[],
            canonical_input_digest_sha256: &self.canonical_input_digest_sha256,
            // Output size is unknown before dispatch. The runtime must enforce
            // the original grant's output limits before retaining any result.
            byte_count: 0,
            item_count: self.root_count,
            policy_revision: subject.policy_revision,
            readiness_revision: subject.readiness_revision,
            now_unix_ms: subject.now_unix_ms,
        })
    }
}

#[cfg(test)]
mod tests;

/// Bind an observed result to the original tool and exact input without retaining content.
pub fn output_digest(
    call: &crate::chat::ToolCall,
    output: &crate::seam::ToolRunOutput,
) -> Result<String, AgentError> {
    let canonical = canonical_tool_permission_input_json(
        &call.name,
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?,
    )
    .map_err(|_| unavailable())?;
    Ok(bound_output_digest(
        "read_result",
        &call.name,
        &canonical,
        output,
    ))
}

/// Failed calls retain their raw input, including malformed JSON, without
/// creating a successful read receipt or discarding the original input error.
pub fn error_output_digest(
    call: &crate::chat::ToolCall,
    output: &crate::seam::ToolRunOutput,
) -> String {
    bound_output_digest("read_error", &call.name, &call.arguments_json, output)
}

fn bound_output_digest(
    domain: &str,
    tool_name: &str,
    arguments: &str,
    output: &crate::seam::ToolRunOutput,
) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for value in [
        domain,
        tool_name,
        arguments,
        &output.content,
        output.image_data_url.as_deref().unwrap_or(""),
    ] {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value.as_bytes());
    }
    format!("{:x}", hash.finalize())
}
