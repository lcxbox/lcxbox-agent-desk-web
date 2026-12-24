//! Exact original input labels, without prompt or result bytes. These labels
//! constrain later derivations; their existence grants no new source access.

use super::{ModelInputLineage, project_model_input_lineage_entries, sink_metadata_size};
use crate::sink_authorizer::{MAX_SINK_BYTES, SinkProjectionAudit};
use desk_agent_protocol::data_lineage::{
    ContentRef, DataEnvelope, DestinationIdentity, RetentionBoundary, Sensitivity,
};
use serde::{Deserialize, Serialize};

mod export;
pub use export::NativeModelInputExport;

/// Compact reference to an already-archived native model output. The full
/// upstream `source_envelope_ids` list is stored once on its own archive row,
/// never nested into later snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelOutputInputRef {
    pub envelope_id: String,
    pub output_digest_sha256: String,
    pub output_label_sha256: String,
    pub size_bytes: u64,
    pub sensitivity: Sensitivity,
    pub allowed_destinations: Vec<DestinationIdentity>,
    pub retention: RetentionBoundary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_object_id: Option<String>,
}

impl ModelOutputInputRef {
    pub const SOURCE_PROVIDER_ID: &'static str = "external-model";
    pub const SOURCE_TOOL_NAME: &'static str = crate::model_message_labels::sources::MODEL_RESPONSE;

    pub fn from_envelope(envelope: &DataEnvelope) -> Result<Self, &'static str> {
        envelope
            .validate()
            .map_err(|_| "invalid native model output reference")?;
        if !crate::ai_agent::source_registry::is_native_output_policy_source_envelope(envelope) {
            return Err("compact model output ref requires a native model output label");
        }
        let digest = envelope
            .content_sha256()
            .ok_or("compact model output ref requires immutable content digest")?;
        let output_label_sha256 = super::model_output_label_sha256(envelope)?;
        let value = Self {
            envelope_id: envelope.envelope_id.clone(),
            output_digest_sha256: digest.to_owned(),
            output_label_sha256,
            size_bytes: envelope.content.size_bytes(),
            sensitivity: envelope.sensitivity,
            allowed_destinations: envelope.allowed_destinations.clone(),
            retention: envelope.retention,
            source_object_id: envelope.provenance.source_object_id.clone(),
        };
        value.validate()?;
        Ok(value)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.envelope_id.trim().is_empty()
            || self.envelope_id.len() > 256
            || self.envelope_id.chars().any(char::is_control)
            || self.output_digest_sha256.len() != 64
            || !self
                .output_digest_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || self.output_label_sha256.len() != 64
            || !self
                .output_label_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || self.size_bytes == 0
        {
            return Err("invalid compact model output ref");
        }
        for destination in &self.allowed_destinations {
            destination
                .validate()
                .map_err(|_| "invalid compact model output destination")?;
        }
        if let Some(object_id) = &self.source_object_id
            && (object_id.trim().is_empty()
                || object_id.len() > 512
                || object_id.chars().any(char::is_control))
        {
            return Err("invalid compact model output source object id");
        }
        Ok(())
    }

    pub fn source_provider_id(&self) -> &'static str {
        Self::SOURCE_PROVIDER_ID
    }

    pub fn source_tool_name(&self) -> &'static str {
        Self::SOURCE_TOOL_NAME
    }
}

/// Explicit distinction between a full envelope and a compact reference to an
/// archived native model output so empty `source_envelope_ids` can never
/// masquerade as a non-output leaf.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeModelInputEntry {
    Full(Box<DataEnvelope>),
    ArchivedModelOutput(ModelOutputInputRef),
}

impl NativeModelInputEntry {
    pub fn from_envelope(envelope: &DataEnvelope) -> Result<Self, &'static str> {
        if crate::ai_agent::source_registry::is_native_output_policy_source_envelope(envelope)
            && envelope.content_sha256().is_some()
        {
            Ok(Self::ArchivedModelOutput(
                ModelOutputInputRef::from_envelope(envelope)?,
            ))
        } else {
            Ok(Self::Full(Box::new(envelope.clone())))
        }
    }

    pub fn envelope_id(&self) -> &str {
        match self {
            Self::Full(env) => &env.envelope_id,
            Self::ArchivedModelOutput(item) => &item.envelope_id,
        }
    }

    pub fn content_sha256(&self) -> Option<&str> {
        match self {
            Self::Full(env) => env.content_sha256(),
            Self::ArchivedModelOutput(item) => Some(&item.output_digest_sha256),
        }
    }

    pub fn output_label_sha256(&self) -> Result<String, &'static str> {
        match self {
            Self::Full(env) => super::model_output_label_sha256(env),
            Self::ArchivedModelOutput(item) => Ok(item.output_label_sha256.clone()),
        }
    }

    pub fn size_bytes(&self) -> u64 {
        match self {
            Self::Full(env) => env.content.size_bytes(),
            Self::ArchivedModelOutput(item) => item.size_bytes,
        }
    }

    pub fn sensitivity(&self) -> Sensitivity {
        match self {
            Self::Full(env) => env.sensitivity,
            Self::ArchivedModelOutput(item) => item.sensitivity,
        }
    }

    pub fn allowed_destinations(&self) -> &[DestinationIdentity] {
        match self {
            Self::Full(env) => &env.allowed_destinations,
            Self::ArchivedModelOutput(item) => &item.allowed_destinations,
        }
    }

    pub fn retention(&self) -> RetentionBoundary {
        match self {
            Self::Full(env) => env.retention,
            Self::ArchivedModelOutput(item) => item.retention,
        }
    }

    pub fn effective_retention(&self) -> RetentionBoundary {
        match self {
            Self::Full(env) => match env.content {
                ContentRef::EphemeralObservation {
                    expires_at_unix_ms, ..
                } => env.retention.most_restrictive(RetentionBoundary {
                    expires_at_unix_ms: Some(expires_at_unix_ms),
                    delete_with_run: true,
                }),
                _ => env.retention,
            },
            Self::ArchivedModelOutput(item) => item.retention,
        }
    }

    pub fn source_provider_id(&self) -> &str {
        match self {
            Self::Full(env) => &env.provenance.source_provider_id,
            Self::ArchivedModelOutput(item) => item.source_provider_id(),
        }
    }

    pub fn source_tool_name(&self) -> &str {
        match self {
            Self::Full(env) => &env.provenance.source_tool_name,
            Self::ArchivedModelOutput(item) => item.source_tool_name(),
        }
    }

    pub fn source_object_id(&self) -> Option<&str> {
        match self {
            Self::Full(env) => env.provenance.source_object_id.as_deref(),
            Self::ArchivedModelOutput(item) => item.source_object_id.as_deref(),
        }
    }

    pub fn source_envelope_ids(&self) -> &[String] {
        match self {
            Self::Full(env) => &env.provenance.source_envelope_ids,
            Self::ArchivedModelOutput(_) => &[],
        }
    }

    pub fn is_native_output_policy_source(&self) -> bool {
        match self {
            Self::Full(env) => {
                crate::ai_agent::source_registry::is_native_output_policy_source_envelope(env)
            }
            Self::ArchivedModelOutput(_) => true,
        }
    }

    pub fn as_full(&self) -> Option<&DataEnvelope> {
        match self {
            Self::Full(env) => Some(env),
            Self::ArchivedModelOutput(_) => None,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Full(env) => env
                .validate()
                .map_err(|_| "invalid native input snapshot label"),
            Self::ArchivedModelOutput(item) => item.validate(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeModelInputSnapshot {
    pub destination: DestinationIdentity,
    pub total_bytes: u64,
    pub envelopes: Vec<NativeModelInputEntry>,
    pub exports: Vec<NativeModelInputExport>,
    /// Roots of stored text the inputs repeat, each referenced by at least one
    /// input label. They are leaves for retention only: never sent, audited or
    /// exported themselves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stored_roots: Vec<crate::model_content::StoredRoot>,
}

impl NativeModelInputSnapshot {
    pub fn capture(
        audit: &SinkProjectionAudit,
        envelopes: &[DataEnvelope],
    ) -> Result<Self, &'static str> {
        Self::capture_with_exports(audit, envelopes, &[])
    }

    pub fn capture_with_exports(
        audit: &SinkProjectionAudit,
        envelopes: &[DataEnvelope],
        exports: &[NativeModelInputExport],
    ) -> Result<Self, &'static str> {
        Self::capture_with_roots(audit, envelopes, exports, &[])
    }

    pub fn capture_with_roots(
        audit: &SinkProjectionAudit,
        envelopes: &[DataEnvelope],
        exports: &[NativeModelInputExport],
        stored_roots: &[crate::model_content::StoredRoot],
    ) -> Result<Self, &'static str> {
        if envelopes.is_empty() || envelopes.len() > MAX_SINK_BYTES {
            return Err("invalid native input snapshot count");
        }
        let entries = envelopes
            .iter()
            .map(NativeModelInputEntry::from_envelope)
            .collect::<Result<Vec<_>, _>>()?;
        sink_metadata_size(&(&audit.destination, audit.total_bytes, &entries, exports))?;
        project_model_input_lineage_entries(audit, &entries)
            .map_err(|_| "native input snapshot changed its exact sink")?;
        let mut unique = std::collections::BTreeMap::new();
        for edge in exports {
            if unique
                .insert(&edge.transformation.output_envelope_id, edge)
                .is_some_and(|old| old != edge)
            {
                return Err("conflicting native export metadata");
            }
        }
        let value = Self {
            destination: audit.destination.clone(),
            total_bytes: audit.total_bytes as u64,
            envelopes: entries,
            exports: unique.into_values().cloned().collect(),
            stored_roots: stored_roots.to_vec(),
        };
        value.validate_exports()?;
        value.validate_stored_roots()?;
        Ok(value)
    }

    /// Every stored root is a valid root of a stored-root contract, appears
    /// once, and is a parent of at least one input.
    fn validate_stored_roots(&self) -> Result<(), &'static str> {
        let referenced = self
            .policy_sources()
            .into_iter()
            .flat_map(|input| input.source_envelope_ids())
            .collect::<std::collections::BTreeSet<_>>();
        let mut seen = std::collections::BTreeSet::new();
        for root in &self.stored_roots {
            root.label
                .validate()
                .map_err(|_| "invalid stored root label")?;
            if crate::ai_agent::source_registry::stored_root_contract(&root.label).is_none()
                || !seen.insert(&root.label.envelope_id)
                || !referenced.contains(&root.label.envelope_id)
            {
                return Err("stored root is not a referenced stored-text root");
            }
        }
        Ok(())
    }

    pub fn audit(&self) -> Result<SinkProjectionAudit, &'static str> {
        if self.envelopes.is_empty()
            || self.envelopes.len() > MAX_SINK_BYTES
            || self.total_bytes == 0
            || self.total_bytes > MAX_SINK_BYTES as u64
        {
            return Err("invalid native input snapshot bounds");
        }
        self.destination
            .validate()
            .map_err(|_| "invalid native input snapshot recipient")?;
        if !matches!(self.destination, DestinationIdentity::Model { .. }) {
            return Err("native input snapshot requires a model sink");
        }
        sink_metadata_size(self)?;
        for entry in &self.envelopes {
            entry.validate()?;
        }
        self.validate_exports()?;
        self.validate_stored_roots()?;
        Ok(SinkProjectionAudit {
            destination: self.destination.clone(),
            envelope_ids: self
                .envelopes
                .iter()
                .map(|input| input.envelope_id().to_owned())
                .collect(),
            total_bytes: self.total_bytes as usize,
        })
    }

    pub fn input_lineage(&self) -> Result<Vec<ModelInputLineage>, &'static str> {
        let audit = self.audit()?;
        project_model_input_lineage_entries(&audit, &self.envelopes)
            .map_err(|_| "invalid original input labels")
    }

    pub fn validate(
        &self,
        audit: &SinkProjectionAudit,
        lineage: &[ModelInputLineage],
    ) -> Result<(), &'static str> {
        let original = self.audit()?;
        if original.destination != audit.destination
            || original.total_bytes != audit.total_bytes
            || original.envelope_ids != audit.envelope_ids
        {
            return Err("native input snapshot replaced its original sink");
        }
        self.require_lineage(&original, lineage)
    }

    fn require_lineage(
        &self,
        audit: &SinkProjectionAudit,
        lineage: &[ModelInputLineage],
    ) -> Result<(), &'static str> {
        let actual = project_model_input_lineage_entries(audit, &self.envelopes)
            .map_err(|_| "invalid original input labels")?;
        if actual != lineage {
            return Err("native input snapshot replaced its original lineage");
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn fingerprint(&self) -> Result<String, &'static str> {
        let audit = self.audit()?;
        project_model_input_lineage_entries(&audit, &self.envelopes)
            .map_err(|_| "invalid native input snapshot labels")?;
        super::sink_metadata_sha256(self)
    }

    pub fn validate_export_authorization(
        &self,
        authorization_id: &str,
    ) -> Result<(), &'static str> {
        self.validate_exports()?;
        for edge in &self.exports {
            edge.validate_authorization(authorization_id)?;
        }
        Ok(())
    }

    /// Ordered original labels before identity-preserving sink exports. These
    /// remain historical metadata and grant no fresh source or sink permission.
    /// This view uses the snapshot validated at its native/storage boundary.
    pub fn policy_sources(&self) -> Vec<&NativeModelInputEntry> {
        let exports = self
            .exports
            .iter()
            .map(|edge| {
                (
                    edge.transformation.output_envelope_id.as_str(),
                    &edge.source,
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        self.envelopes
            .iter()
            .map(|input| exports.get(input.envelope_id()).copied().unwrap_or(input))
            .collect()
    }

    fn validate_exports(&self) -> Result<(), &'static str> {
        if self.exports.len() > self.envelopes.len() {
            return Err("native export metadata exceeds its input count");
        }
        let mut labels = std::collections::BTreeMap::new();
        for label in &self.envelopes {
            if labels
                .insert(label.envelope_id(), label)
                .is_some_and(|old| old != label)
            {
                return Err("native input identity has conflicting full labels");
            }
        }
        let mut originals = std::collections::BTreeMap::new();
        let mut used = std::collections::BTreeSet::new();
        for edge in &self.exports {
            let projected = labels
                .get(edge.transformation.output_envelope_id.as_str())
                .copied()
                .ok_or("native export is absent from its actual input set")?;
            if !used.insert(&edge.transformation.output_envelope_id) {
                return Err("duplicate native export metadata");
            }
            edge.validate(&self.destination, projected)?;
            if labels
                .get(edge.source.envelope_id())
                .is_some_and(|old| *old != &edge.source)
                || originals
                    .insert(edge.source.envelope_id(), &edge.source)
                    .is_some_and(|old| old != &edge.source)
            {
                return Err("native export source identity has conflicting full labels");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
