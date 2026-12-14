//! Closed create-new local artifact inputs shared by both orchestrators.

use super::*;
use desk_agent_protocol::{
    communication::LocalDraftDocument,
    computer_use::{FilePatchAction, WordReportWebSource, table::TableSource},
    document_conversion::{DocumentConversionOptions, DocumentConvertAction},
};

pub const TEXT_ARTIFACT_MEDIA_TYPE: &str = "text/plain;charset=utf-8";
pub const XLSX_ARTIFACT_MEDIA_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
pub const DOCX_ARTIFACT_MEDIA_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

/// Validate a text publication and its backup as one device receipt.
pub fn validate_text_create_completion(
    file_name: &str,
    content_utf8: &str,
    completed: &desk_agent_protocol::computer_use::ComputerActionCompleted,
    now_unix_ms: i64,
) -> Result<(), AgentError> {
    use desk_agent_protocol::computer_use::{ComputerActionOutput, ComputerActionResultClass};
    use sha2::{Digest, Sha256};
    let verified = completed.result == ComputerActionResultClass::Verified;
    let Some(output) = &completed.output else {
        if completed.result == ComputerActionResultClass::DefinitelyNotStarted {
            return if completed
                .facts
                .iter()
                .all(|fact| !fact.changed && !fact.verified)
            {
                Ok(())
            } else {
                Err(unavailable())
            };
        }
        return if !verified && completed.facts.iter().all(|fact| !fact.verified) {
            Ok(())
        } else {
            Err(unavailable())
        };
    };
    let ComputerActionOutput::TextCreate(output) = output else {
        return Err(unavailable());
    };
    if !output.recovery.is_valid() {
        return Err(unavailable());
    }
    let Some(file) = &output.artifact else {
        return if completed.result == ComputerActionResultClass::OutcomeUnknown
            && completed.facts.iter().all(|fact| !fact.verified)
        {
            Ok(())
        } else {
            Err(unavailable())
        };
    };
    if verified
        && matches!(
            completed.facts.as_slice(),
            [fact] if fact.index == 0 && fact.changed && fact.verified
        )
        && file.validate().is_ok()
        && file.file_name == file_name
        && file.media_type == TEXT_ARTIFACT_MEDIA_TYPE
        && file.size_bytes == content_utf8.len() as u64
        && file.digest_sha256 == format!("{:x}", Sha256::digest(content_utf8.as_bytes()))
        && desk_utils::datetime::parse_rfc3339(&file.file.expires_at)
            .is_ok_and(|expiry| desk_utils::datetime::unix_millis(expiry) > now_unix_ms)
    {
        return Ok(());
    }
    Err(unavailable())
}

fn unavailable() -> AgentError {
    error(
        AgentErrorKind::PermissionDenied,
        "local artifact input or original directory selection is unavailable",
        false,
        true,
    )
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TextArgs {
    file_name: String,
    content_utf8: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SpreadsheetArgs {
    file_name: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SpreadsheetFormulaArgs {
    file_name: String,
    target_cell: String,
    formula: String,
    locale: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WordArgs {
    file_name: String,
    title: String,
    #[serde(default)]
    web_search_call_id: Option<String>,
    #[serde(default)]
    web_sources: Vec<WordReportWebSource>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalDraftArgs {
    file_name: String,
    draft: LocalDraftDocument,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentConvertArgs {
    output_name: String,
    conversion: DocumentConversionOptions,
}

fn safe_leaf(value: &str, suffix: Option<&str>) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && !matches!(value, "." | "..")
        && !value.ends_with(['.', ' '])
        && !value
            .chars()
            .any(|character| character.is_control() || "\\/:*?\"<>|".contains(character))
        && suffix.is_none_or(|suffix| {
            value.len() > suffix.len() && value.to_ascii_lowercase().ends_with(suffix)
        })
}

fn bounded_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

fn table_error(message: &'static str) -> AgentError {
    error(AgentErrorKind::InvalidInput, message, false, true)
}

fn table_source(
    call: &mut ToolCall,
    columns: usize,
    rows: usize,
) -> Result<TableSource, AgentError> {
    let mut args: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    let source = match (args.remove("preview_id"), args.remove("table")) {
        (Some(serde_json::Value::String(id)), None) if bounded_text(&id, 128) => {
            TableSource::PreviewId(id)
        }
        (None, Some(value)) => {
            let table:desk_agent_protocol::computer_use::table::InlineTable=serde_json::from_value(value).map_err(|_| table_error("Supply table columns and rows. Use integers or {\"decimal\":\"12.50\"} for numbers."))?;
            table.validate(columns, rows).map_err(table_error)?;
            TableSource::Table(table)
        }
        _ => return Err(table_error("Supply exactly one of preview_id and table.")),
    };
    call.arguments_json = serde_json::Value::Object(args).to_string();
    Ok(source)
}

/// Parse and validate one typed create-new action. The optional Word Search id
/// is intentionally not copied to the worker action: the durable Agent loop
/// resolves it against the original Web result and freezes that envelope in
/// [`crate::action_result::ActionResultOrigin`] before dispatch.
pub fn artifact_action_from_call(call: &ToolCall) -> Result<FilePatchAction, AgentError> {
    let mut call = without_directory_selector(call)?;
    match call.name.as_str() {
        crate::work_directory::TOOL => {
            let args = crate::work_directory::parse(&call)?;
            Ok(FilePatchAction::CreateWorkDirectory {
                parent_path: args.parent_path,
                name: args.name,
            })
        }
        crate::tool_names::CREATE_TEXT_FILE => {
            let args: TextArgs =
                serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
            if !safe_leaf(&args.file_name, None) || args.content_utf8.len() > 65_536 {
                return Err(unavailable());
            }
            Ok(FilePatchAction::CreateTextArtifact {
                file_name: args.file_name,
                content_utf8: args.content_utf8,
            })
        }
        "create_workbook" => {
            let source = table_source(&mut call, 64, 1000)?;
            let args: SpreadsheetArgs =
                serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
            if !safe_leaf(&args.file_name, Some(".xlsx")) {
                return Err(unavailable());
            }
            Ok(FilePatchAction::CreateSpreadsheetArtifact {
                source,
                file_name: args.file_name,
            })
        }
        "create_formula_workbook" => {
            let source = table_source(&mut call, 63, 1000)?;
            let args: SpreadsheetFormulaArgs =
                serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
            if !safe_leaf(&args.file_name, Some(".xlsx")) {
                return Err(unavailable());
            }
            let sheets = match &source {
                TableSource::Table(_) => vec!["Merged".into()],
                TableSource::PreviewId(_) => vec!["Merged".into(), "Statistics".into()],
            };
            let validated = crate::spreadsheet_formula::validate_formula_patch(
                &args.formula,
                &args.target_cell,
                &args.locale,
                &sheets,
            )
            .map_err(|_| unavailable())?;
            if !matches!(
                &validated.target,
                crate::spreadsheet_formula::FormulaExpr::Cell { reference }
                    if reference.sheet.as_deref() == Some("Merged") && match &source {
                        TableSource::PreviewId(_) => true,
                        TableSource::Table(table) => usize::from(reference.column) == table.columns.len()+1 && (2..=table.rows.len()+1).contains(&(reference.row as usize)),
                    }
            ) {
                return Err(unavailable());
            }
            Ok(FilePatchAction::CreateSpreadsheetFormulaArtifact {
                source,
                file_name: args.file_name,
                target_cell: args.target_cell,
                formula: args.formula,
                locale: args.locale,
                formula_policy_digest_sha256: validated.ast_digest_sha256,
            })
        }
        "create_word_report" => {
            let source = table_source(&mut call, 16, 250)?;
            let args: WordArgs =
                serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
            if !safe_leaf(&args.file_name, Some(".docx"))
                || args.title.trim().is_empty()
                || args.title.chars().count() > 160
                || args.title.chars().any(char::is_control)
                || args.web_search_call_id.is_some() == args.web_sources.is_empty()
                || args
                    .web_search_call_id
                    .as_ref()
                    .is_some_and(|id| !bounded_text(id, 128))
                || args.web_sources.len() > 8
                || args.web_sources.iter().any(|source| {
                    !bounded_text(&source.title, 240)
                        || source.url.len() > 2_048
                        || !source.url.starts_with("https://")
                        || source.url.chars().any(char::is_control)
                })
            {
                return Err(unavailable());
            }
            let unique = args
                .web_sources
                .iter()
                .map(|source| (&source.title, &source.url))
                .collect::<std::collections::HashSet<_>>();
            if unique.len() != args.web_sources.len() {
                return Err(unavailable());
            }
            Ok(FilePatchAction::CreateWordReportArtifact {
                source,
                file_name: args.file_name,
                title: args.title,
                web_sources: args.web_sources,
            })
        }
        "create_local_message_draft" => {
            let args: LocalDraftArgs =
                serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
            if !safe_leaf(&args.file_name, Some(".draft.txt")) || args.draft.validate().is_err() {
                return Err(unavailable());
            }
            Ok(FilePatchAction::CreateLocalCommunicationDraftArtifact {
                file_name: args.file_name,
                draft: args.draft,
            })
        }
        _ => Err(unavailable()),
    }
}

/// The selector participates in canonical grant input but is not a worker path
/// or file action argument. Its authority is resolved by the session store.
pub fn without_directory_selector(call: &ToolCall) -> Result<ToolCall, AgentError> {
    let mut args: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    let args = args.as_object_mut().ok_or_else(unavailable)?;
    if let Some(selector) = args.remove("directory_request_id")
        && selector
            .as_str()
            .is_none_or(|id| id.is_empty() || id.len() > 256 || id.chars().any(char::is_control))
    {
        return Err(unavailable());
    }
    Ok(ToolCall {
        arguments_json: serde_json::to_string(args).map_err(|_| unavailable())?,
        ..call.clone()
    })
}

pub struct ArtifactCallPreflight {
    target: ObjectRef,
    action: ComputerActionKind,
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

impl ArtifactCallPreflight {
    pub fn supports(tool_name: &str) -> bool {
        tool_name == crate::work_directory::TOOL || Self::needs_directory(tool_name)
    }
    pub fn needs_directory(tool_name: &str) -> bool {
        matches!(
            tool_name,
            crate::tool_names::CREATE_TEXT_FILE
                | "create_workbook"
                | "create_formula_workbook"
                | "create_word_report"
                | "create_local_message_draft"
                | crate::tool_names::CONVERT_DOCUMENT
        )
    }

    pub fn from_session(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        session: &crate::session::PersistedAgentSession,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        Self::from_device_session(
            registry,
            surface,
            session,
            &session.device_id,
            call,
            now_unix_ms,
        )
    }

    pub fn from_device_session(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        session: &crate::session::PersistedAgentSession,
        device_id: &str,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        let destination =
            crate::file_scope::select_device_directory(session, device_id, call, now_unix_ms)
                .map_err(|_| unavailable())?;
        if call.name == crate::tool_names::CONVERT_DOCUMENT {
            let source = crate::provider_preflight::text_file::document_source_evidence_on_device(
                session,
                device_id,
                call,
                now_unix_ms,
            )?;
            Self::build_document(
                registry,
                surface,
                call,
                &source.reference,
                source.sha256,
                &destination,
                now_unix_ms,
            )
        } else {
            Self::build(
                registry,
                surface,
                call,
                std::slice::from_ref(&destination),
                now_unix_ms,
            )
        }
    }

    /// Check a frozen document-conversion plan against the original model call.
    /// This only detects persisted-plan drift. Dispatch must still re-resolve the
    /// source receipt and destination directory from authoritative session state.
    pub fn frozen_document_resources(
        call: &ToolCall,
        target: &ObjectRef,
        action: &ComputerActionKind,
    ) -> Result<Vec<String>, AgentError> {
        if call.name != crate::tool_names::CONVERT_DOCUMENT {
            return Err(unavailable());
        }
        let ComputerActionKind::DocumentConversion(document) = action else {
            return Err(unavailable());
        };
        let action_call = crate::provider_preflight::text_file::selection::without_selectors(call)?;
        let action_call = without_directory_selector(&action_call)?;
        let args: DocumentConvertArgs =
            serde_json::from_str(&action_call.arguments_json).map_err(|_| unavailable())?;
        if target != &document.destination_parent
            || document.source.object_kind != ObjectKind::File
            || document.destination_parent.object_kind != ObjectKind::Directory
            || args.output_name != document.output_name
            || args.conversion != document.conversion
            || document.validate().is_err()
        {
            return Err(unavailable());
        }
        Ok(fresh_object_resource_scope(&[
            document.source.clone(),
            document.destination_parent.clone(),
        ]))
    }

    pub fn build(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        call: &ToolCall,
        selected_objects: &[ObjectRef],
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        let capability = registry
            .capability_for_tool(&call.name)
            .ok_or_else(unavailable)?;
        let provider = registry
            .provider_for_capability(&capability.wire.capability_id)
            .ok_or_else(unavailable)?;
        let directories = selected_objects
            .iter()
            .filter(|reference| reference.object_kind == ObjectKind::Directory)
            .collect::<Vec<_>>();
        if !Self::supports(&call.name)
            || !matches!(
                surface,
                ProductSurface::OssPersonalOwner | ProductSurface::ManagerPersonalOwner
            )
            || !capability.wire.surfaces.contains(&surface)
            || capability.wire.authorization_hint.resources
                != [AuthorizationResourceKind::FreshObjectReference]
            || call.arguments_json.len() > capability.wire.limits.max_input_bytes as usize
            || directories.len() != 1
            || now_unix_ms == 0
        {
            return Err(unavailable());
        }
        let target = directories[0].clone();
        let expiry = if call.name == crate::work_directory::TOOL {
            crate::work_directory::expiry(&target)
                .filter(|&t| t > now_unix_ms)
                .ok_or_else(unavailable)?
        } else {
            u64::MAX
        };
        let action = ComputerActionKind::File(artifact_action_from_call(call)?);
        if action.required_capability() != capability.required_capability {
            return Err(unavailable());
        }
        let canonical_input_json = canonical_tool_permission_input_json(
            &call.name,
            serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?,
        )
        .map_err(|_| unavailable())?;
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
            canonical_input_digest_sha256: format!(
                "{:x}",
                Sha256::digest(canonical_input_json.as_bytes())
            ),
            canonical_input_json,
            operation_scope,
            risk_tier: classify_provider_call(capability, call)?,
            valid_until_unix_ms: expiry,
        })
    }

    pub fn build_document(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        call: &ToolCall,
        source: &ObjectRef,
        expected_source_sha256: Option<String>,
        destination: &ObjectRef,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        let capability = registry
            .capability_for_tool(&call.name)
            .ok_or_else(unavailable)?;
        let provider = registry
            .provider_for_capability(&capability.wire.capability_id)
            .ok_or_else(unavailable)?;
        if call.name != crate::tool_names::CONVERT_DOCUMENT
            || !matches!(
                surface,
                ProductSurface::OssPersonalOwner | ProductSurface::ManagerPersonalOwner
            )
            || !capability.wire.surfaces.contains(&surface)
            || capability.wire.authorization_hint.resources
                != [AuthorizationResourceKind::FreshObjectReference]
            || call.arguments_json.len() > capability.wire.limits.max_input_bytes as usize
            || source.object_kind != ObjectKind::File
            || destination.object_kind != ObjectKind::Directory
            || now_unix_ms == 0
        {
            return Err(unavailable());
        }
        let action_call = crate::provider_preflight::text_file::selection::without_selectors(call)?;
        let action_call = without_directory_selector(&action_call)?;
        let args: DocumentConvertArgs =
            serde_json::from_str(&action_call.arguments_json).map_err(|_| unavailable())?;
        let action = ComputerActionKind::DocumentConversion(DocumentConvertAction {
            source: source.clone(),
            destination_parent: destination.clone(),
            expected_source_sha256,
            output_name: args.output_name,
            conversion: args.conversion,
        });
        let ComputerActionKind::DocumentConversion(document) = &action else {
            unreachable!()
        };
        document.validate().map_err(|_| unavailable())?;
        if action.required_capability() != capability.required_capability {
            return Err(unavailable());
        }
        let canonical_input_json = canonical_tool_permission_input_json(
            &call.name,
            serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?,
        )
        .map_err(|_| unavailable())?;
        let operation_scope = canonical_compiled_scope(
            &capability.wire.authorization_hint.resources,
            capability.wire.effect,
        )
        .ok_or_else(unavailable)?
        .operations;
        let valid_until_unix_ms = [source, destination]
            .iter()
            .filter_map(|reference| desk_utils::datetime::parse_rfc3339(&reference.expires_at).ok())
            .filter_map(|value| u64::try_from(desk_utils::datetime::unix_millis(value)).ok())
            .min()
            .filter(|expiry| *expiry > now_unix_ms)
            .ok_or_else(unavailable)?;
        Ok(Self {
            target: destination.clone(),
            action,
            capability: capability.clone(),
            provider_id: provider.wire.provider_id.clone(),
            surface,
            canonical_input_digest_sha256: format!(
                "{:x}",
                Sha256::digest(canonical_input_json.as_bytes())
            ),
            canonical_input_json,
            resource_scope: fresh_object_resource_scope(&[source.clone(), destination.clone()]),
            operation_scope,
            risk_tier: classify_provider_call(capability, call)?,
            valid_until_unix_ms,
        })
    }

    pub fn target(&self) -> &ObjectRef {
        &self.target
    }
    pub fn action(&self) -> &ComputerActionKind {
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
    pub fn resource_scope(&self) -> &[String] {
        &self.resource_scope
    }
    pub fn adapter_version(&self) -> &'static str {
        match &self.action {
            ComputerActionKind::File(
                FilePatchAction::CreateWorkDirectory { .. }
                | FilePatchAction::CreateTextArtifact { .. }
                | FilePatchAction::CreateLocalCommunicationDraftArtifact { .. },
            ) => crate::ai_agent::FILE_ARTIFACT_ADAPTER_VERSION,
            ComputerActionKind::File(
                FilePatchAction::CreateSpreadsheetArtifact { .. }
                | FilePatchAction::CreateSpreadsheetFormulaArtifact { .. }
                | FilePatchAction::CreateWordReportArtifact { .. },
            ) => crate::ai_agent::SPREADSHEET_FILE_ADAPTER_VERSION,
            ComputerActionKind::DocumentConversion(_) => {
                crate::ai_agent::DOCUMENT_CONVERSION_ADAPTER_VERSION
            }
            _ => unreachable!("artifact preflight only constructs create-new actions"),
        }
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

#[cfg(test)]
mod tests;

/// Verify a created text artifact against its original, store-authenticated
/// create call. Other artifact formats need their own native evidence.
pub fn verify_text_artifact_output(
    tool_name: &str,
    canonical_input: &str,
    artifact: &desk_agent_protocol::computer_use::CreatedFileArtifactOutput,
) -> Result<(), &'static str> {
    use sha2::{Digest, Sha256};
    artifact
        .validate()
        .map_err(|_| "invalid created artifact")?;
    if tool_name != crate::tool_names::CREATE_TEXT_FILE {
        return Ok(());
    }
    let call = ToolCall {
        id: "artifact-evidence".into(),
        name: tool_name.into(),
        arguments_json: canonical_input.into(),
    };
    let FilePatchAction::CreateTextArtifact {
        file_name,
        content_utf8,
    } = artifact_action_from_call(&call).map_err(|_| "invalid artifact call")?
    else {
        return Err("artifact call is not a text artifact");
    };
    if artifact.file_name != file_name
        || artifact.size_bytes != content_utf8.len() as u64
        || artifact.media_type != TEXT_ARTIFACT_MEDIA_TYPE
        || artifact.digest_sha256 != format!("{:x}", Sha256::digest(content_utf8.as_bytes()))
    {
        return Err("created artifact differs from its call");
    }
    Ok(())
}

#[cfg(test)]
mod inline_tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn require_one_valid_source_before_authorization() {
        let action = |name: &str, args: Value| {
            artifact_action_from_call(&ToolCall {
                id: "create".into(),
                name: name.into(),
                arguments_json: args.to_string(),
            })
        };
        let table = json!({"columns":["code","total"],"rows":[["001",{"decimal":"1.20"}]]});
        assert!(matches!(
            action(
                "create_workbook",
                json!({"file_name":"a.xlsx","table":table})
            ),
            Ok(FilePatchAction::CreateSpreadsheetArtifact {
                source: TableSource::Table(_),
                ..
            })
        ));
        for args in [
            json!({"file_name":"a.xlsx","table":table,"preview_id":"v1"}),
            json!({"file_name":"a.xlsx"}),
            json!({"file_name":"a.xlsx","table":null}),
        ] {
            assert!(action("create_workbook", args).is_err());
        }
        for bad in [
            json!({"columns":[" a","a"],"rows":[[1,2]]}),
            json!({"columns":["a"],"rows":[[1,2]]}),
            json!({"columns":["a"],"rows":[[9999999999999999_i64]]}),
            json!({"columns":["a"],"rows":[[1.5]]}),
            json!({"columns":["a"],"rows":[["\u{1}"]]}),
            json!({"columns":["a"],"rows":[["x".repeat(8193)]]}),
        ] {
            assert!(action("create_workbook", json!({"file_name":"a.xlsx","table":bad})).is_err());
        }
        let word = json!({"file_name":"a.docx","title":"Test","table":{"columns":["a"],"rows":vec![vec![1];251]}});
        assert!(action("create_word_report", word).is_err());
        let mut args = json!({"file_name":"a.xlsx","table":table,"formula":"=SUM(B2:B2)","target_cell":"Merged!C2","locale":"en-US-a1"});
        assert!(action("create_formula_workbook", args.clone()).is_ok());
        args["target_cell"] = json!("Merged!B2");
        assert!(action("create_formula_workbook", args).is_err());
    }
}
