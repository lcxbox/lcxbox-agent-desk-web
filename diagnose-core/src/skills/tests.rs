use super::*;
use crate::ai_agent::source_registry::{
    RegisteredSourceContract, SOURCE_CONTRACT_REVISION, registered_leaf,
};

fn destination() -> DestinationIdentity {
    DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    }
}

fn load(skill_ref: &str, resource: Option<&str>) -> ToolCall {
    let args = match resource {
        Some(path) => json!({"skill_ref":skill_ref,"resource":path}),
        None => json!({"skill_ref":skill_ref}),
    };
    ToolCall {
        id: format!("load-{skill_ref}-{}", resource.unwrap_or("body")),
        name: crate::tool_names::SKILL_LOAD.into(),
        arguments_json: args.to_string(),
    }
}

fn call(resource: Option<&str>) -> ToolCall {
    load(NAME, resource)
}

fn bundled() -> SkillCatalog {
    SkillCatalog::default()
}

fn bundled_mut(state: &mut SkillState) -> &mut SkillSnapshot {
    state
        .uses
        .iter_mut()
        .find_map(|u| match u {
            SkillUse::Bundled(snapshot) => Some(snapshot),
            SkillUse::Stored(_) => None,
        })
        .unwrap()
}

fn entry(scope: SkillScope, name: &str, version: u64) -> StoredSkillEntry {
    StoredSkillEntry {
        skill_id: format!("id-{name}"),
        scope,
        name: name.into(),
        description: format!("Use {name}."),
        version,
        origin: SkillOrigin::Imported,
        size_bytes: 14 + 9,
        resources: vec![SkillFileMeta {
            path: "scripts/run.py".into(),
            kind: SkillResourceKind::Script,
            language: Some("python".into()),
            size_bytes: 9,
            is_binary: false,
            media_type: None,
        }],
        disable_model_invocation: false,
        user_invocable: true,
        argument_hint: None,
        execution_context: Default::default(),
        when_to_use: None,
    }
}

fn owner_proof() -> Option<(&'static str, u64)> {
    Some(("owner", 1))
}

fn content(name: &str, version: u64) -> StoredSkillContent {
    StoredSkillContent {
        skill_id: format!("id-{name}"),
        version,
        body: format!("# {name} v{version}\n"),
        allowed_tools: None,
        resources: vec![SkillResource {
            path: "scripts/run.py".into(),
            kind: SkillResourceKind::Script,
            language: Some("python".into()),
            text: "print(1)\n".into(),
        }],
        assets: Vec::new(),
        authored: None,
    }
}

#[test]
fn openui_rendering_defaults_on_and_only_loaded_instructions_survive_disabling() {
    let mut state = SkillState::default();
    let mut catalog = bundled();
    assert!(state.openui_enabled(1, &catalog));
    assert!(state.uses(1).is_empty());
    state
        .apply(1, &load("bundled/openui", None), &catalog)
        .unwrap();
    assert!(state.openui_enabled(1, &catalog));
    assert!(state.openui_enabled(2, &catalog));
    assert!(state.uses(2).is_empty());
    assert!(
        state
            .project(1, owner_proof(), &destination(), &catalog)
            .unwrap()
            .iter()
            .any(|m| m.text.contains("GeneratedChart"))
    );
    catalog.disabled_bundled.push("openui".into());
    assert!(state.openui_enabled(1, &catalog));
    assert!(!state.openui_enabled(2, &catalog));
    assert!(!SkillState::default().openui_enabled(1, &catalog));
    assert!(
        SkillState::default()
            .apply(2, &load("bundled/openui", None), &catalog)
            .is_err()
    );
}

#[test]
fn explicit_openui_instructions_are_reusable_until_disabled_for_a_new_input() {
    let mut session = history_session();
    let mut catalog = bundled();
    session.input_revision = 1;
    session.begin_focus_epoch(1, []).unwrap();
    session
        .skills
        .activate_explicit(
            1,
            &[ExplicitSkillInvocation {
                skill_ref: "bundled/openui".into(),
                arguments: None,
            }],
            &catalog,
        )
        .unwrap();
    let mut message = ChatMessage::text("select", ChatRole::User, "Chart");
    history::capture_explicit(&session, &mut message, &catalog).unwrap();
    session.conversation.push(message);
    let projected = |session: &crate::session::PersistedAgentSession, catalog: &SkillCatalog| {
        let (_, prepared) =
            history::prepare(session, catalog, owner_proof(), &destination()).unwrap();
        prepared
            .values()
            .flatten()
            .filter(|m| m.text.contains("GeneratedChart("))
            .count()
    };
    catalog.disabled_bundled.push("openui".into());
    assert_eq!(projected(&session, &catalog), 1);
    session.input_revision += 1;
    session.skills.reset_for_input(session.input_revision);
    assert_eq!(projected(&session, &catalog), 0);
    assert_eq!(projected(&session, &bundled()), 1);
}

#[test]
fn discovers_metadata_and_loads_instructions_and_reference_separately() {
    let mut state = SkillState::default();
    let before = state
        .project_for_request(
            1,
            owner_proof(),
            &destination(),
            &bundled(),
            &Recommendations {
                issue_read: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(before.len(), 1);
    assert!(before[0].text.contains("bundled/issue-analysis"));
    assert!(!before[0].text.contains("# Issue analysis"));
    let (receipt, root) = state.apply(1, &call(None), &bundled()).unwrap();
    assert!(root.is_none(), "a bundled receipt needs no stored root");
    assert!(!receipt.contains("# Issue analysis"));
    assert!(receipt.contains(CHECKLIST_PATH));
    let loaded = state
        .project(1, owner_proof(), &destination(), &bundled())
        .unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[1].role, ChatRole::System);
    assert!(loaded[1].text.contains("# Issue analysis"));
    state
        .apply(1, &call(Some(CHECKLIST_PATH)), &bundled())
        .unwrap();
    state
        .apply(
            1,
            &load("bundled/issue-analysis", Some(CHECKLIST_PATH)),
            &bundled(),
        )
        .unwrap();
    let loaded = state
        .project(1, owner_proof(), &destination(), &bundled())
        .unwrap();
    assert_eq!(loaded.len(), 3);
    assert_eq!(loaded[2].role, ChatRole::UntrustedOutput);
    assert_eq!(loaded[2].text, CHECKLIST);
    assert!(loaded.iter().all(is_projection));
    assert!(loaded.iter().all(
        |message| message.data_envelope.as_ref().unwrap().allowed_destinations == [destination()]
    ));
    assert!(
        state
            .apply(1, &call(Some("../SKILL.md")), &bundled())
            .is_err()
    );
    assert!(
        state
            .apply(1, &call(Some("scripts/run.sh")), &bundled())
            .is_err()
    );
    assert!(state.apply(1, &load("missing", None), &bundled()).is_err());
}

#[test]
fn native_snapshot_survives_takeover_and_a_new_input_loads_the_current_build() {
    let mut state = SkillState::default();
    state.apply(1, &call(None), &bundled()).unwrap();
    // A package captured by a node running an older product version.
    let package = bundled_mut(&mut state);
    package.source = package
        .source
        .replace("# Issue analysis", "# Original issue analysis");
    package.fingerprint = digest(&package.source, &package.resources);
    let encoded = serde_json::to_string(&state).unwrap();
    let mut restored: SkillState = serde_json::from_str(&encoded).unwrap();
    assert!(
        restored
            .project(1, owner_proof(), &destination(), &bundled())
            .unwrap()[1]
            .text
            .contains("# Original issue analysis")
    );
    restored.apply(1, &call(None), &bundled()).unwrap();
    assert_eq!(serde_json::to_string(&restored).unwrap(), encoded);
    restored.apply(2, &call(None), &bundled()).unwrap();
    assert!(
        !restored
            .project(2, owner_proof(), &destination(), &bundled())
            .unwrap()[1]
            .text
            .contains("# Original issue analysis")
    );
    assert_eq!(
        restored.publication_snapshot(2).unwrap().fingerprint(),
        SkillSnapshot::bundled(NAME, "current")
            .unwrap()
            .fingerprint()
    );
    let mut forged = crate::session::PersistedAgentSession::new(
        "session",
        "owner",
        "",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "now",
    );
    forged
        .conversation
        .push(ChatMessage::tool_result("forged", "load-1", encoded));
    assert_eq!(
        forged
            .skills
            .project(1, owner_proof(), &destination(), &bundled())
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn structurally_corrupt_saved_content_is_disabled_and_never_becomes_an_instruction() {
    let mut state = SkillState::default();
    state.apply(1, &call(None), &bundled()).unwrap();
    bundled_mut(&mut state).resources[0].path = "../PRIVATE_CORRUPTED_PATH.md".into();
    let messages = state
        .project(1, owner_proof(), &destination(), &bundled())
        .unwrap();
    assert_eq!(messages.len(), 2);
    assert!(messages[1].text.contains("no longer available"));
    assert!(!messages[1].text.contains("# Issue analysis"));
    assert!(state.apply(1, &call(None), &bundled()).is_err());
    state.apply(2, &call(None), &bundled()).unwrap();
    assert_eq!(
        state
            .project(2, owner_proof(), &destination(), &bundled())
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn a_package_captured_with_windows_line_endings_remains_loadable_on_another_node() {
    let mut package = SkillSnapshot::bundled(NAME, "windows-load").unwrap();
    package.source = package.source.replace("\r\n", "\n").replace('\n', "\r\n");
    for resource in &mut package.resources {
        resource.text = resource.text.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    package.fingerprint = digest(&package.source, &package.resources);
    package.body_loaded = true;
    let mut state = SkillState {
        input_revision: 1,
        uses: vec![SkillUse::Bundled(package)],
    };
    state
        .apply(1, &call(Some(CHECKLIST_PATH)), &bundled())
        .unwrap();
    let projected = state
        .project(1, owner_proof(), &destination(), &bundled())
        .unwrap();
    assert!(projected[1].text.contains("# Issue analysis\r\n"));
    assert_eq!(projected[2].role, ChatRole::UntrustedOutput);
}

#[test]
fn disabled_bundled_skills_are_hidden_and_cannot_be_loaded() {
    let catalog = SkillCatalog {
        disabled_bundled: vec![NAME.into()],
        ..Default::default()
    };
    let mut state = SkillState::default();
    let projected = state
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap();
    assert!(!projected[0].text.contains(NAME));
    assert!(state.apply(1, &call(None), &catalog).is_err());
}

#[test]
fn platform_and_personal_skills_use_their_own_roles_and_registered_labels() {
    let catalog = SkillCatalog {
        stored: vec![
            entry(SkillScope::Platform, "deploy", 3),
            entry(SkillScope::Personal, "notes", 1),
        ],
        loaded: vec![content("deploy", 3), content("notes", 1)],
        disabled_bundled: vec![],
    };
    let mut state = SkillState::default();
    let catalogue = &state
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap()[0];
    assert!(catalogue.text.contains("platform/deploy"));
    assert!(catalogue.text.contains("personal/notes"));
    state.apply(1, &load("deploy", None), &catalog).unwrap();
    state
        .apply(1, &load("personal/notes", None), &catalog)
        .unwrap();
    state
        .apply(1, &load("personal/notes", Some("scripts/run.py")), &catalog)
        .unwrap();
    assert!(
        state
            .apply(
                1,
                &load("personal/notes", Some("scripts/other.py")),
                &catalog
            )
            .is_err()
    );
    assert_eq!(
        state.loaded_stored(1),
        [("id-deploy".to_owned(), 3), ("id-notes".to_owned(), 1)]
    );
    let messages = state
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap();
    assert_eq!(messages.len(), 4);
    let (platform, personal, file) = (&messages[1], &messages[2], &messages[3]);
    assert_eq!(platform.role, ChatRole::System);
    assert!(platform.text.contains("PLATFORM SKILL deploy v3"));
    assert_eq!(personal.role, ChatRole::User);
    assert!(personal.text.contains("OWNER SKILL notes v1"));
    assert_eq!(file.role, ChatRole::UntrustedOutput);
    assert!(file.text.contains("print(1)"));
    assert!(messages.iter().all(is_projection));
    let contract = |message: &ChatMessage| {
        registered_leaf(
            message.data_envelope.as_ref().unwrap(),
            1,
            SOURCE_CONTRACT_REVISION,
        )
        .unwrap()
        .unwrap()
        .contract
    };
    assert_eq!(contract(platform), RegisteredSourceContract::PlatformSkill);
    assert_eq!(contract(personal), RegisteredSourceContract::PersonalSkill);
    assert_eq!(contract(file), RegisteredSourceContract::PersonalSkill);
}

#[test]
fn a_loaded_version_is_kept_without_changing_the_catalogue_prefix() {
    let v1 = SkillCatalog {
        stored: vec![entry(SkillScope::Personal, "notes", 1)],
        loaded: vec![],
        disabled_bundled: vec![],
    };
    let mut state = SkillState::default();
    state.apply(1, &load("notes", None), &v1).unwrap();
    let v2 = SkillCatalog {
        stored: vec![entry(SkillScope::Personal, "notes", 2)],
        loaded: vec![content("notes", 1)],
        disabled_bundled: vec![],
    };
    let messages = state
        .project(1, owner_proof(), &destination(), &v2)
        .unwrap();
    assert_eq!(
        messages[0].text,
        SkillState::default()
            .project(1, owner_proof(), &destination(), &v1)
            .unwrap()[0]
            .text
    );
    assert!(!messages[0].text.contains("\"version\""));
    assert_eq!(
        state.tool(1, &v2).spec.description,
        state.tool(2, &bundled()).spec.description
    );
    assert!(messages[1].text.contains("# notes v1"));
    // Without the pinned content the skill is reported unavailable.
    let gone = SkillCatalog {
        loaded: vec![],
        ..v2.clone()
    };
    assert!(
        state
            .project(1, owner_proof(), &destination(), &gone)
            .unwrap()[1]
            .text
            .contains("no longer available")
    );
    state.apply(2, &load("notes", None), &v2).unwrap();
    assert_eq!(state.loaded_stored(2), [("id-notes".to_owned(), 2)]);
}

#[test]
fn loads_over_the_budget_return_a_receipt_and_change_nothing() {
    let mut big = entry(SkillScope::Platform, "huge", 1);
    big.size_bytes = (MAX_LOADED_BYTES + 1) as u64 + 9;
    let catalog = SkillCatalog {
        stored: vec![big],
        loaded: vec![],
        disabled_bundled: vec![],
    };
    let mut state = SkillState::default();
    let (receipt, root) = state.apply(1, &load("huge", None), &catalog).unwrap();
    assert!(
        root.is_some(),
        "a stored skill's receipt carries its version root"
    );
    assert!(receipt.contains("exceeds_budget"));
    assert!(state.uses(1).is_empty());
}

#[test]
fn catalogue_stays_within_its_budget() {
    let stored: Vec<_> = (0..200)
        .map(|i| {
            let mut e = entry(SkillScope::Platform, &format!("skill-{i}"), 1);
            e.description = "d".repeat(2000);
            e
        })
        .collect();
    let catalog = SkillCatalog {
        stored,
        ..Default::default()
    };
    let message = &SkillState::default()
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap()[0];
    assert!(message.text.len() < MAX_CATALOG_BYTES + 512);
    assert!(message.text.contains("omitted"));
}

#[test]
fn loading_a_skill_cannot_expand_a_coordinator_or_worker_tool_authority() {
    use crate::{registry, session::PersistedAgentSession, subagent::AgentRole};
    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = PersistedAgentSession::new("session", "owner", "", 1, scope, "now");
    session.agent_role = AgentRole::Coordinator {
        workbench_id: "root".into(),
        issue_source: None,
        request_id: None,
    };
    let tool = session.skills.tool(1, &bundled());
    assert!(
        registry::lookup_for_session(
            std::slice::from_ref(&tool),
            crate::tool_names::SKILL_LOAD,
            &session
        )
        .is_some()
    );
    session.skills.apply(1, &call(None), &bundled()).unwrap();
    assert!(!session.agent_role.allows_effect(ToolEffect::Mutating));
    assert!(!session.agent_role.allows_effect(ToolEffect::ExternalWrite));
    assert!(session.scope_snapshot.granted.is_empty());
    assert!(personal_visible(&session));
}

#[test]
fn publication_uses_the_native_skill_snapshot_and_rejects_replacement_instruction_text() {
    use crate::{
        external_tools::*, input_read_context::ReadContextSelection, issue_reply::ReplyOrigin,
    };
    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut held =
        crate::session::PersistedAgentSession::new("worker", "owner", "", 1, scope, "now");
    held.input_revision = 1;
    held.current_turn_id = Some("turn".into());
    held.skills.apply(1, &call(None), &bundled()).unwrap();
    held.skills
        .apply(1, &call(Some(CHECKLIST_PATH)), &bundled())
        .unwrap();
    // Platform and personal skills never join a publication.
    let catalog = SkillCatalog {
        stored: vec![entry(SkillScope::Platform, "deploy", 1)],
        ..Default::default()
    };
    held.skills
        .apply(1, &load("deploy", None), &catalog)
        .unwrap();
    let access = IssueAccess {
        connection_ref: "forge".into(),
        target: IssueTarget {
            platform: IssuePlatform::Gitea,
            instance: "https://forge.test/".into(),
            account_id: 3,
            repository_id: 42,
            owner: "org".into(),
            repository: "project".into(),
            issue_number: 4,
            issue_id: 82,
            private: false,
            internal: false,
        },
    };
    let origin = ReplyOrigin {
        actor_id: "owner".into(),
        root_conversation_id: "root".into(),
        request_id: "request".into(),
        execution_conversation_id: "worker".into(),
        tool_call_id: "publish".into(),
        input_revision: 1,
        control_revision: held.control_revision,
        authorization_id: "grant".into(),
        authorization_revision: 1,
    };
    let mut selected = ReadContextSelection::capture(&[], &held.scope_snapshot).unwrap();
    selected.external_issues.push(access.clone());
    let read = ToolCall {
        id: "read".into(),
        name: crate::tool_names::ISSUE_READ.into(),
        arguments_json: json!({"tool_ref":access.tool_ref(),"args":{"method":"get"}}).to_string(),
    };
    let text = "Authorized issue workset";
    let mut material = ChatMessage::text("issue", ChatRole::UntrustedOutput, text);
    material.data_envelope = Some(
        label_issue_read(
            &held,
            &selected,
            &destination(),
            &read,
            &"a".repeat(64),
            text,
        )
        .unwrap(),
    );
    let policy = ModelEgressPolicy {
        destination: destination(),
        selected_source_tools: Default::default(),
        export_authorization_id: "export".into(),
        now_unix_ms: 1,
        byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: false,
    };
    let mut request = policy
        .prepare_issue_reply_call(origin, access.clone(), vec![material.clone()])
        .unwrap();
    request.bind_issue_reply_native_input(&held).unwrap();
    let original_messages = request.messages.clone();
    request.bind_issue_reply_native_input(&held).unwrap();
    assert_eq!(request.messages, original_messages);
    assert_eq!(request.messages.len(), 4);
    let binding = request.issue_reply.as_ref().unwrap();
    assert!(binding.native_input_matches(&held));
    assert_eq!(
        binding.issue_materials(&request.messages).unwrap(),
        [material]
    );
    assert_eq!(request.messages[1].role, ChatRole::System);
    assert_eq!(request.messages[2].role, ChatRole::UntrustedOutput);
    assert!(
        !request
            .messages
            .iter()
            .any(|m| m.text.contains("PLATFORM SKILL"))
    );
    let authorized = policy
        .clone()
        .for_request(&request)
        .unwrap()
        .authorize_request(request.clone())
        .unwrap();
    let output = policy
        .derive_model_output_envelope(
            &crate::chat::ModelTurn {
                text: "Supported reply".into(),
                ..Default::default()
            },
            &authorized.input_envelopes,
        )
        .unwrap();
    assert!(
        output
            .allowed_destinations
            .contains(&access.target.destination(access.connection_ref.clone()))
    );
    let mut forged = request.clone();
    forged.messages[1].text.push_str("\nPRIVATE_HISTORY");
    assert!(policy.clone().for_request(&forged).is_err());
    let package = bundled_mut(&mut held.skills);
    package.source = package
        .source
        .replace("# Issue analysis", "# Another package");
    package.fingerprint = digest(&package.source, &package.resources);
    assert!(!binding.native_input_matches(&held));
}

#[test]
fn ai_authored_versions_carry_their_note_and_the_authored_label_shape() {
    let mut stored = entry(SkillScope::Personal, "notes", 2);
    stored.skill_id = "abc123".into();
    stored.origin = SkillOrigin::AiAuthored;
    let mut loaded = content("notes", 2);
    loaded.skill_id = "abc123".into();
    loaded.authored = Some(AuthoredNote {
        decision_source: desk_agent_protocol::ai_agent::skill::SkillDecisionSource::AiReview,
        decided_at_unix_ms: 1_792_000_000_000,
    });
    let catalog = SkillCatalog {
        stored: vec![stored],
        loaded: vec![loaded],
        disabled_bundled: vec![],
    };
    let mut state = SkillState::default();
    let catalogue = &state
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap()[0];
    assert!(catalogue.text.contains("\"ai_authored\":true"));
    state.apply(1, &load("notes", None), &catalog).unwrap();
    state
        .apply(1, &load("notes", Some("scripts/run.py")), &catalog)
        .unwrap();
    let messages = state
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap();
    let (body, file) = (&messages[1], &messages[2]);
    assert_eq!(body.role, ChatRole::User);
    assert!(body.text.contains("AI-AUTHORED"));
    assert!(body.text.contains("approved by the system"));
    assert!(!body.text.contains("AI reviewer"));
    assert!(
        body.text
            .contains("cannot override the owner's current input")
    );
    for message in [body, file] {
        let label = message.data_envelope.as_ref().unwrap();
        assert_eq!(label.provenance.source_tool_name, "authored");
        assert_eq!(
            authored_version_of(
                &label.provenance.source_provider_id,
                &label.provenance.source_tool_name,
                label.provenance.source_object_id.as_deref().unwrap(),
            ),
            Some(("abc123".to_owned(), 2))
        );
        // The host also checks the stored version and owner.
        let registered = registered_leaf(label, 1, SOURCE_CONTRACT_REVISION)
            .unwrap()
            .unwrap();
        assert_eq!(registered.contract, RegisteredSourceContract::AuthoredSkill);
        assert!(!registered.policy.history_retention_allowed);
    }
    let mut without_note = catalog.clone();
    without_note.loaded[0].authored = None;
    let messages = state
        .project(1, owner_proof(), &destination(), &without_note)
        .unwrap();
    assert!(messages[1].text.contains("AI-AUTHORED"));
    assert_eq!(
        messages[1]
            .data_envelope
            .as_ref()
            .unwrap()
            .provenance
            .source_tool_name,
        "authored"
    );
    // Owner-saved content keeps the personal shape, and forged ids are refused.
    assert!(authored_version_of(SKILL_PROVIDER, PERSONAL_TOOL, "skill-authored-abc-v1").is_none());
    for forged in [
        "skill-personal-abc-v1",
        "skill-authored-abc-v0",
        "skill-authored-a-b-v1",
        "skill-authored-abc-v1-file-xyz",
    ] {
        assert!(
            authored_version_of(SKILL_PROVIDER, AUTHORED_TOOL, forged).is_none(),
            "{forged}"
        );
    }
}

/// Stored skill names and descriptions keep their skill's policy: the
/// catalogue cites each skill's root, and an AI-authored skill's root names
/// its version so hosts can check ownership.
#[test]
fn the_catalogue_cites_each_stored_skill_root() {
    use crate::ai_agent::source_registry::{
        NativeInputPolicyRegistration, RegisteredSourceContract, SOURCE_CONTRACT_REVISION,
        stored_root_contract,
    };
    let mut authored = entry(SkillScope::Personal, "authored", 1);
    authored.skill_id = "idauthored".into();
    authored.origin = SkillOrigin::AiAuthored;
    let catalog = SkillCatalog {
        stored: vec![
            entry(SkillScope::Personal, "notes", 1),
            entry(SkillScope::Platform, "deploy", 1),
            authored,
        ],
        loaded: vec![],
        disabled_bundled: vec![],
    };
    let catalogue = SkillState::default()
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap()
        .remove(0);
    let label = catalogue.data_envelope.clone().unwrap();
    assert!(
        label
            .envelope_id
            .starts_with(crate::model_message_labels::COMPOSED_RESULT_PREFIX)
    );
    let contracts = catalogue
        .stored_roots
        .iter()
        .map(|root| stored_root_contract(&root.label).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(catalogue.stored_roots.len(), 3);
    for contract in [
        RegisteredSourceContract::PersonalSkill,
        RegisteredSourceContract::PlatformSkill,
        RegisteredSourceContract::AuthoredSkill,
    ] {
        assert!(contracts.contains(&contract), "{contracts:?}");
    }
    let authored_root = catalogue
        .stored_roots
        .iter()
        .find(|root| {
            stored_root_contract(&root.label) == Some(RegisteredSourceContract::AuthoredSkill)
        })
        .unwrap();
    assert_eq!(
        authored_version_of(
            &authored_root.label.provenance.source_provider_id,
            &authored_root.label.provenance.source_tool_name,
            authored_root
                .label
                .provenance
                .source_object_id
                .as_deref()
                .unwrap(),
        ),
        Some(("idauthored".to_owned(), 1))
    );
    let audit = crate::sink_authorizer::SinkProjectionAudit {
        destination: destination(),
        envelope_ids: vec![label.envelope_id.clone()],
        total_bytes: catalogue.text.len(),
    };
    let snapshot = crate::model_egress::NativeModelInputSnapshot::capture_with_roots(
        &audit,
        std::slice::from_ref(&label),
        &[],
        &catalogue.stored_roots,
    )
    .unwrap();
    let registration =
        NativeInputPolicyRegistration::capture(&snapshot, SOURCE_CONTRACT_REVISION, 1).unwrap();
    assert_eq!(
        registration.leaves[0].as_ref().map(|leaf| leaf.contract),
        Some(RegisteredSourceContract::NativeControl)
    );
    // With only compiled skills the catalogue stays public server text.
    let bundled_only = SkillState::default()
        .project(1, owner_proof(), &destination(), &bundled())
        .unwrap()
        .remove(0);
    assert!(bundled_only.stored_roots.is_empty());
    assert!(crate::model_egress::is_public_system_prompt(
        bundled_only.data_envelope.as_ref().unwrap()
    ));
}

#[test]
fn bundled_browser_messaging_skills_load_disable_independently_and_never_authorize_publication() {
    assert_eq!(
        bundled_names(),
        ["issue-analysis", "gmail-web", "slack-web", "openui"]
    );
    let mut state = SkillState::default();
    let catalogue = state
        .project_for_request(
            1,
            owner_proof(),
            &destination(),
            &bundled(),
            &Recommendations {
                web_devices: vec!["d1".into()],
                ..Default::default()
            },
        )
        .unwrap();
    assert!(catalogue[0].text.contains("bundled/gmail-web"));
    assert!(catalogue[0].text.contains("bundled/slack-web"));

    for skill in ["gmail-web", "slack-web"] {
        let (receipt, root) = state.apply(1, &load(skill, None), &bundled()).unwrap();
        assert!(root.is_none());
        assert!(receipt.contains(&format!("bundled/{skill}")));
        assert!(state.publication_snapshot(1).is_none());
    }

    let loaded = state
        .project(1, owner_proof(), &destination(), &bundled())
        .unwrap();
    assert!(
        loaded
            .iter()
            .any(|msg| msg.text.contains("# Gmail Web Workflow"))
    );
    assert!(
        loaded
            .iter()
            .any(|msg| msg.text.contains("# Slack Web Workflow"))
    );

    let mut disabled = bundled();
    disabled.disabled_bundled.push("gmail-web".into());
    let mut disabled_state = SkillState::default();
    let filtered = disabled_state
        .project_for_request(
            1,
            owner_proof(),
            &destination(),
            &disabled,
            &Recommendations {
                web_devices: vec!["d1".into()],
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!filtered[0].text.contains("bundled/gmail-web"));
    assert!(filtered[0].text.contains("bundled/slack-web"));
    assert!(
        disabled_state
            .apply(1, &load("gmail-web", None), &disabled)
            .is_err()
    );
    assert!(
        disabled_state
            .apply(1, &load("slack-web", None), &disabled)
            .is_ok()
    );
}

#[test]
fn disable_model_invocation_and_user_invocable_and_when_to_use_are_enforced() {
    let mut model_blocked = entry(SkillScope::Platform, "deploy-prod", 1);
    model_blocked.disable_model_invocation = true;
    let mut model_only = entry(SkillScope::Personal, "bg-hints", 1);
    model_only.user_invocable = false;
    model_only.when_to_use = Some("Inspect when checking cluster health".into());
    let mut same_name_platform = entry(SkillScope::Platform, "overlap", 1);
    same_name_platform.user_invocable = false;
    let same_name_personal = entry(SkillScope::Personal, "overlap", 1);

    let catalog = SkillCatalog {
        stored: vec![
            model_blocked,
            model_only,
            same_name_platform,
            same_name_personal,
        ],
        loaded: vec![
            content("deploy-prod", 1),
            content("bg-hints", 1),
            content("overlap", 1),
        ],
        disabled_bundled: vec![],
    };

    let mut state = SkillState::default();
    let catalogue = &state
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap()[0];
    assert!(!catalogue.text.contains("deploy-prod"));
    assert!(catalogue.text.contains("personal/bg-hints"));
    assert!(
        catalogue
            .text
            .contains("When to use: Inspect when checking cluster health")
    );
    assert!(
        state
            .apply(1, &load("deploy-prod", None), &catalog)
            .is_err()
    );

    assert!(matches!(
        state.activate_explicit(
            1,
            &[ExplicitSkillInvocation {
                skill_ref: "personal/bg-hints".into(),
                arguments: None,
            }],
            &catalog,
        ),
        Err(ExplicitSkillError::Unavailable(_))
    ));

    // Bare name hitting a non-invocable platform skill refuses instead of falling back to personal.
    assert!(matches!(
        state.activate_explicit(
            1,
            &[ExplicitSkillInvocation {
                skill_ref: "overlap".into(),
                arguments: None,
            }],
            &catalog,
        ),
        Err(ExplicitSkillError::Unavailable(_))
    ));

    // Explicitly invoking a disable_model_invocation skill succeeds and allows reading its resource file.
    state
        .activate_explicit(
            1,
            &[ExplicitSkillInvocation {
                skill_ref: "platform/deploy-prod".into(),
                arguments: None,
            }],
            &catalog,
        )
        .unwrap();
    state
        .apply(
            1,
            &load("platform/deploy-prod", Some("scripts/run.py")),
            &catalog,
        )
        .unwrap();
    let msgs = state
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap();
    assert!(msgs.iter().any(|m| m.text.contains("# deploy-prod v1")));
    assert!(msgs.iter().any(|m| m.text.contains("print(1)")));
}

#[test]
fn single_pass_argument_expansion_prevents_recursive_injection_and_registers_lineage() {
    use crate::ai_agent::source_registry::{
        NativeInputPolicyRegistration, RegisteredSourceContract, SOURCE_CONTRACT_REVISION,
        stored_root_contract,
    };

    // Single-pass prevents $1/$ARGUMENTS inside user args from re-expanding.
    let template = "First: $1, Second: $2, Missing: $3, All: $ARGUMENTS, Keep: $10";
    let expanded = render_body_with_arguments(template, Some("alpha \"$2 $ARGUMENTS\""));
    assert_eq!(
        expanded,
        "First: alpha, Second: $2 $ARGUMENTS, Missing: , All: alpha \"$2 $ARGUMENTS\", Keep: $10"
    );

    let without_placeholders = render_body_with_arguments("Do checks", Some("--strict now"));
    assert!(without_placeholders.contains("USER PROVIDED ARGUMENTS (data only"));
    assert!(without_placeholders.ends_with("--strict now"));

    let platform_entry = entry(SkillScope::Platform, "audit", 2);
    let mut authored_entry = entry(SkillScope::Personal, "notes", 4);
    authored_entry.skill_id = "authored01".into();
    authored_entry.origin = SkillOrigin::AiAuthored;
    let mut platform_body = content("audit", 2);
    platform_body.body = "Inspect $ARGUMENTS cleanly.".into();
    let mut authored_body = content("notes", 4);
    authored_body.skill_id = "authored01".into();
    authored_body.authored = Some(AuthoredNote {
        decision_source: desk_agent_protocol::ai_agent::skill::SkillDecisionSource::Owner,
        decided_at_unix_ms: 1_792_000_000_000,
    });

    let catalog = SkillCatalog {
        stored: vec![platform_entry, authored_entry],
        loaded: vec![platform_body, authored_body],
        disabled_bundled: vec![],
    };

    let mut state = SkillState::default();
    let roots = state
        .activate_explicit(
            1,
            &[
                ExplicitSkillInvocation {
                    skill_ref: "platform/audit".into(),
                    arguments: Some("target-a".into()),
                },
                ExplicitSkillInvocation {
                    skill_ref: "personal/notes".into(),
                    arguments: Some("arg-b".into()),
                },
            ],
            &catalog,
        )
        .unwrap();
    assert_eq!(roots.len(), 2);

    let msgs = state
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap();
    assert_eq!(msgs.len(), 3);
    assert!(msgs.iter().all(is_projection));

    for msg in &msgs[1..] {
        assert_eq!(msg.role, ChatRole::User);
        let label = msg.data_envelope.as_ref().unwrap();
        assert_eq!(label.sensitivity, Sensitivity::UserContent);
        let audit = crate::sink_authorizer::SinkProjectionAudit {
            destination: destination(),
            envelope_ids: vec![label.envelope_id.clone()],
            total_bytes: msg.text.len(),
        };
        let snapshot = crate::model_egress::NativeModelInputSnapshot::capture_with_roots(
            &audit,
            std::slice::from_ref(label),
            &[],
            &msg.stored_roots,
        )
        .unwrap();
        let registration =
            NativeInputPolicyRegistration::capture(&snapshot, SOURCE_CONTRACT_REVISION, 1).unwrap();
        assert_eq!(
            registration.leaves[0].as_ref().map(|leaf| leaf.contract),
            Some(RegisteredSourceContract::NativeControl)
        );
        let derived = registration
            .complete_leaf_text_policy(&snapshot)
            .unwrap()
            .unwrap();
        assert!(derived.derived_visible_text_allowed);
        assert!(!derived.no_copy);
    }

    let platform_contracts: Vec<_> = msgs[1]
        .stored_roots
        .iter()
        .map(|root| stored_root_contract(&root.label).unwrap())
        .collect();
    assert!(platform_contracts.contains(&RegisteredSourceContract::PlatformSkill));
    assert!(platform_contracts.contains(&RegisteredSourceContract::StoredText));

    let authored_root = msgs[2]
        .stored_roots
        .iter()
        .find(|root| {
            stored_root_contract(&root.label) == Some(RegisteredSourceContract::AuthoredSkill)
        })
        .unwrap();
    assert_eq!(
        authored_version_of(
            &authored_root.label.provenance.source_provider_id,
            &authored_root.label.provenance.source_tool_name,
            authored_root
                .label
                .provenance
                .source_object_id
                .as_deref()
                .unwrap(),
        ),
        Some(("authored01".to_owned(), 4))
    );

    // Consecutive turns reusing the same skill with different arguments produce distinct message IDs.
    state
        .activate_explicit(
            2,
            &[ExplicitSkillInvocation {
                skill_ref: "platform/audit".into(),
                arguments: Some("target-b".into()),
            }],
            &catalog,
        )
        .unwrap();
    let turn2_msgs = state
        .project(2, owner_proof(), &destination(), &catalog)
        .unwrap();
    assert_ne!(msgs[1].message_id, turn2_msgs[1].message_id);
    assert!(turn2_msgs[1].text.contains("Inspect target-b cleanly."));
    assert!(!turn2_msgs[1].text.contains("target-a"));

    // Explicit bundled skill with arguments is never treated as an issue-publication snapshot.
    let mut bundled_explicit = SkillState::default();
    bundled_explicit
        .activate_explicit(
            1,
            &[ExplicitSkillInvocation {
                skill_ref: "bundled/issue-analysis".into(),
                arguments: Some("case-42".into()),
            }],
            &bundled(),
        )
        .unwrap();
    assert!(bundled_explicit.publication_snapshot(1).is_none());
    let bundled_msgs = bundled_explicit
        .project(1, owner_proof(), &destination(), &bundled())
        .unwrap();
    assert!(bundled_msgs[1].text.contains("case-42"));
    assert_eq!(bundled_msgs[1].stored_roots.len(), 1);
}

#[test]
fn load_skill_lists_binary_assets_and_blocks_inline_load() {
    let binary_meta = SkillFileMeta {
        path: "assets/Inter.ttf".into(),
        kind: SkillResourceKind::Asset,
        language: None,
        size_bytes: 4096,
        is_binary: true,
        media_type: Some("font/ttf".into()),
    };
    let mut stored_entry = entry(SkillScope::Platform, "canvas-design", 1);
    stored_entry.size_bytes = 18 + 9 + 4096;
    stored_entry.resources.push(binary_meta.clone());
    let mut stored_content = content("canvas-design", 1);
    stored_content.assets = vec![binary_meta];
    let catalog = SkillCatalog {
        stored: vec![stored_entry],
        loaded: vec![stored_content],
        disabled_bundled: Vec::new(),
    };

    let mut state = SkillState::default();
    let (receipt, _) = state
        .apply(1, &load("platform/canvas-design", None), &catalog)
        .unwrap();
    let parsed_receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    let files = parsed_receipt["files"].as_array().unwrap();
    assert!(
        files
            .iter()
            .any(|f| f["path"] == "assets/Inter.ttf" && f["isBinary"] == true)
    );
    let bytes_before = state.loaded_bytes(&catalog);

    // Attempting to inline a binary asset returns binary_asset_not_inline and consumes no budget.
    let (bin_receipt, _) = state
        .apply(
            1,
            &load("platform/canvas-design", Some("assets/Inter.ttf")),
            &catalog,
        )
        .unwrap();
    let bin_json: serde_json::Value = serde_json::from_str(&bin_receipt).unwrap();
    assert_eq!(bin_json["status"], "binary_asset_not_inline");
    assert_eq!(state.loaded_bytes(&catalog), bytes_before);
    let projected = state
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap();
    assert!(
        !projected
            .iter()
            .any(|msg| msg.text.contains("Inter.ttf") && msg.role == ChatRole::UntrustedOutput)
    );

    // Requesting a binary asset as the very first call does not leave a phantom empty skill entry.
    let mut fresh = SkillState::default();
    let (fresh_bin, _) = fresh
        .apply(
            1,
            &load("platform/canvas-design", Some("assets/Inter.ttf")),
            &catalog,
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&fresh_bin).unwrap()["status"],
        "binary_asset_not_inline"
    );
    assert!(fresh.uses(1).is_empty());
}

#[test]
fn fork_moves_only_selected_bodies_and_preserves_version_and_argument_lineage() {
    let mut fork = entry(SkillScope::Personal, "check", 3);
    fork.execution_context = SkillExecutionContext::Fork;
    let mut body = content("check", 3);
    body.body = "Examine $1".into();
    let catalog = SkillCatalog {
        stored: vec![fork, entry(SkillScope::Platform, "notes", 1)],
        loaded: vec![body, content("notes", 1)],
        ..Default::default()
    };
    let mut state = SkillState::default();
    state
        .activate_explicit(
            7,
            &[
                ExplicitSkillInvocation {
                    skill_ref: "personal/check".into(),
                    arguments: Some("disk".into()),
                },
                ExplicitSkillInvocation {
                    skill_ref: "platform/notes".into(),
                    arguments: None,
                },
            ],
            &catalog,
        )
        .unwrap();
    let children = state.take_forks();
    assert_eq!(children.len(), 1);
    assert_eq!(state.loaded_stored(7), [("id-notes".into(), 1)]);
    let child = &children[0];
    assert!(!child.has_pending_fork());
    assert_eq!(child.loaded_stored(1), [("id-check".into(), 3)]);
    let projected = child
        .project(1, owner_proof(), &destination(), &catalog)
        .unwrap();
    assert!(projected[0].text.contains("\"execution\":\"fork\""));
    assert!(projected[1].text.contains("Examine disk"));
    assert!(projected[1].data_envelope.is_some());
    assert!(
        !state
            .project(7, owner_proof(), &destination(), &catalog)
            .unwrap()
            .iter()
            .any(|m| m.text.contains("Examine disk"))
    );
    state
        .apply(7, &load("check", Some("scripts/run.py")), &catalog)
        .unwrap();
    assert!(!state.has_pending_fork());
    state.apply(7, &load("check", None), &catalog).unwrap();
    assert!(state.has_pending_fork());
    state.inline_forks(ForkFallback::Child);
    assert!(!state.has_pending_fork());
    assert!(
        state
            .project(7, owner_proof(), &destination(), &catalog)
            .unwrap()
            .iter()
            .any(|m| m.text.contains("fork_degraded_to_inline: true"))
    );
}

#[test]
fn recommendations_need_one_viable_device_and_do_not_revoke_explicit_use() {
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let open = registry
        .capability_for_tool("browser_navigate")
        .unwrap()
        .wire
        .capability_id
        .clone();
    let observe = registry
        .capability_for_tool("browser_snapshot_page")
        .unwrap()
        .wire
        .capability_id
        .clone();
    assert!(!Recommendations::browser_ready(std::slice::from_ref(&open)));
    assert!(!Recommendations::browser_ready(std::slice::from_ref(
        &observe
    )));
    assert!(Recommendations::browser_ready(&[open, observe]));
    let mut state = SkillState::default();
    state.apply(1, &call(None), &bundled()).unwrap();
    let mut runtime = ChatMessage::system_event("runtime", "");
    let messages = state
        .project_with_runtime(
            1,
            owner_proof(),
            &destination(),
            &bundled(),
            &Recommendations::default(),
            &mut runtime,
        )
        .unwrap();
    for name in bundled_names() {
        assert_eq!(
            messages[0].text.contains(&format!("bundled/{name}")),
            *name == "openui"
        );
    }
    assert!(!messages[0].text.contains("No issue access"));
    assert!(runtime.text.contains("No issue access"));
    assert!(messages[1].text.contains("# Issue analysis"));
}

fn history_session() -> crate::session::PersistedAgentSession {
    let mut session = crate::session::PersistedAgentSession::new(
        "c",
        "owner",
        "device",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-11-05T00:00:00Z",
    );
    session.surface = crate::session::AgentSessionSurface::AiAgent;
    session
}

fn notes_catalog(version: u64) -> SkillCatalog {
    SkillCatalog {
        stored: vec![entry(SkillScope::Personal, "notes", version)],
        loaded: vec![content("notes", version)],
        ..Default::default()
    }
}

fn select_notes(session: &mut crate::session::PersistedAgentSession, catalog: &SkillCatalog) {
    session.input_revision += 1;
    session
        .begin_focus_epoch(session.input_revision, [])
        .unwrap();
    session
        .skills
        .activate_explicit(
            session.input_revision,
            &[ExplicitSkillInvocation {
                skill_ref: "personal/notes".into(),
                arguments: Some("input-only".into()),
            }],
            catalog,
        )
        .unwrap();
    let mut m = ChatMessage::text(
        format!("user-{}", session.input_revision),
        ChatRole::User,
        "notes",
    );
    history::capture_explicit(session, &mut m, catalog).unwrap();
    session.conversation.push(m);
}

#[test]
fn history_persists_all_versions_without_arguments_and_keeps_proposals_separate() {
    let mut session = history_session();
    let catalog = notes_catalog(3);
    for version in [1, 2, 3, 3] {
        select_notes(&mut session, &notes_catalog(version));
        let (state, prepared) =
            history::prepare(&session, &catalog, owner_proof(), &destination()).unwrap();
        assert!(
            state
                .project(
                    session.input_revision,
                    owner_proof(),
                    &destination(),
                    &notes_catalog(version)
                )
                .unwrap()
                .len()
                == 1
        );
        assert_eq!(
            prepared
                .values()
                .flatten()
                .filter(|m| m.text.contains("input-only"))
                .count(),
            1
        );
    }
    session.input_revision += 1;
    session
        .begin_focus_epoch(session.input_revision, [])
        .unwrap();
    session.skills.reset_for_input(session.input_revision);
    let storage = session.encode_json_for_storage().unwrap();
    assert!(!storage.contains("input-only"));
    assert!(
        !serde_json::to_string(&session.conversation)
            .unwrap()
            .contains("# notes")
    );
    let mut restored = crate::session::PersistedAgentSession::decode_json(&storage).unwrap();
    let (state, prepared) =
        history::prepare(&restored, &catalog, owner_proof(), &destination()).unwrap();
    let chunk = crate::session::encode_history_chunk(&restored.conversation).unwrap();
    let mut history = crate::session::decode_history_chunk(&chunk).unwrap();
    assert_eq!(history, restored.conversation);
    history::insert(&mut history, 0, &prepared);
    assert_eq!(history.len(), 8);
    for (i, version) in [1, 2, 3, 3].iter().enumerate() {
        let body = &history[i * 2 + 1];
        assert!(body.text.contains(&format!("# notes v{version}")));
        assert!(!body.text.contains("input-only"));
        assert_eq!(body.role, ChatRole::User);
        assert!(body.data_envelope.is_some());
    }
    let mut runtime = ChatMessage::system_event("runtime", "");
    let prefix = state
        .project_with_runtime(
            5,
            owner_proof(),
            &destination(),
            &catalog,
            &Recommendations {
                proposals: true,
                ..Default::default()
            },
            &mut runtime,
        )
        .unwrap();
    assert!(!prefix[0].text.contains("\"version\""));
    assert!(runtime.text.contains("\"version\":3"));
    let mut disabled = catalog.clone();
    disabled.stored[0].disable_model_invocation = true;
    assert!(
        history::prepare(&restored, &disabled, owner_proof(), &destination())
            .unwrap()
            .1
            .is_empty()
    );
    restored.trigger_origin = crate::session::TriggerOrigin::ScheduledTask;
    assert!(
        history::prepare(&restored, &catalog, owner_proof(), &destination())
            .unwrap()
            .1
            .is_empty()
    );
}

#[test]
fn stale_resources_and_materialization_require_explicit_reload() {
    let mut session = history_session();
    select_notes(&mut session, &notes_catalog(1));
    session.input_revision += 1;
    session
        .begin_focus_epoch(session.input_revision, [])
        .unwrap();
    let new = notes_catalog(2);
    let read = load("personal/notes", Some("scripts/run.py"));
    assert!(
        session
            .skills
            .clone()
            .apply_to(session.input_revision, &read, &new, Some(&session))
            .is_err()
    );
    assert!(history::check_candidate(&session, "personal/notes", "id-notes", 2).is_err());
    assert!(history::check_candidate(&session, "personal/notes", "id-notes", 1).is_ok());
    select_notes(&mut session, &new);
    assert!(
        session
            .skills
            .clone()
            .apply_to(session.input_revision, &read, &new, Some(&session))
            .is_ok()
    );
    assert!(history::check_candidate(&session, "personal/notes", "id-notes", 2).is_ok());
    let refs = history::archived_refs(&session.conversation);
    session.input_revision += 1;
    session.skills.reset_for_input(session.input_revision);
    session.conversation.clear();
    session
        .archived_chunks
        .push(crate::session::ArchivedChunkRef {
            skill_refs: refs,
            ..Default::default()
        });
    assert!(history::check_candidate(&session, "personal/notes", "id-notes", 2).is_err());
}

#[test]
fn one_shot_selection_cannot_be_promoted_by_a_later_catalogue() {
    let mut session = history_session();
    select_notes(&mut session, &notes_catalog(1));
    let mut restricted = notes_catalog(2);
    restricted.stored[0].disable_model_invocation = true;
    select_notes(&mut session, &restricted);
    assert!(session.conversation.last().unwrap().skill_bodies.is_empty());
    let read = load("personal/notes", Some("scripts/run.py"));
    assert!(
        session
            .skills
            .clone()
            .apply_to(session.input_revision, &read, &restricted, Some(&session))
            .is_ok()
    );
    assert!(history::check_candidate(&session, "personal/notes", "id-notes", 2).is_ok());
    let mut changed = notes_catalog(3);
    changed.loaded.push(content("notes", 2));
    let repeated = session
        .skills
        .clone()
        .apply_to(
            session.input_revision,
            &load("personal/notes", None),
            &changed,
            Some(&session),
        )
        .unwrap();
    assert!(repeated.body.is_none());
    let mut other = ChatMessage::text("other", ChatRole::User, "same request");
    history::capture_explicit(&session, &mut other, &changed).unwrap();
    assert!(other.skill_bodies.is_empty());
}

#[test]
fn same_batch_cannot_double_load_or_exceed_the_skill_budget() {
    let mut state = SkillState::default();
    let mut catalog = SkillCatalog::default();
    for name in ["first", "second"] {
        let mut item = entry(SkillScope::Platform, name, 1);
        item.size_bytes = 128 * 1024;
        catalog.stored.push(item);
    }
    let first = load("first", None);
    assert!(
        state
            .apply_to(1, &first, &catalog, None)
            .unwrap()
            .body
            .is_some()
    );
    assert!(
        state
            .apply_to(1, &first, &catalog, None)
            .unwrap()
            .body
            .is_none()
    );
    let second = state
        .apply_to(1, &load("second", None), &catalog, None)
        .unwrap();
    assert!(second.receipt.contains("exceeds_budget"));
    assert!(second.body.is_none());
}

#[test]
fn repeated_loads_are_individually_authorized_and_charged_once() {
    let mut session = history_session();
    let mut catalog = notes_catalog(1);
    catalog.stored[0].skill_id = "idnotes".into();
    catalog.loaded[0].skill_id = "idnotes".into();
    catalog.stored[0].origin = SkillOrigin::AiAuthored;
    let mut platform = entry(SkillScope::Platform, "guide", 1);
    platform.skill_id = "idguide".into();
    let mut guide = content("guide", 1);
    guide.skill_id = platform.skill_id.clone();
    catalog.stored.push(platform);
    catalog.loaded.push(guide);
    for revision in 1..=2 {
        session.input_revision = revision;
        let invocations =
            ["bundled/issue-analysis", "personal/notes", "platform/guide"].map(|name| {
                ExplicitSkillInvocation {
                    skill_ref: name.into(),
                    arguments: None,
                }
            });
        session
            .skills
            .activate_explicit(revision, &invocations, &catalog)
            .unwrap();
        let mut message = ChatMessage::text(format!("m{revision}"), ChatRole::User, "selected");
        history::capture_explicit(&session, &mut message, &catalog).unwrap();
        session.conversation.push(message);
    }
    let (_, prepared) =
        history::prepare(&session, &catalog, owner_proof(), &destination()).unwrap();
    let mut projected = session.conversation.clone();
    let base = crate::trim::model_context_cost(&projected[0]);
    let cost = history::cost(&projected[0], Some(&prepared));
    assert!(cost > base);
    projected[0].prepared_context_cost.0 = Some(crate::trim::PreparedMessageCost {
        tokens: cost + base,
        replay_tokens: 0,
    });
    history::insert(&mut projected, 0, &prepared);
    assert_eq!(crate::trim::model_context_cost(&projected[0]), base);
    assert_eq!(projected.len(), 8);
    let messages: Vec<_> = projected.into_iter().filter(is_projection).collect();
    assert_eq!(messages.len(), 6);
    for msg in messages.iter().filter(|m| m.text.contains("# notes")) {
        let provenance = &msg.data_envelope.as_ref().unwrap().provenance;
        assert_eq!(
            authored_version_of(
                &provenance.source_provider_id,
                &provenance.source_tool_name,
                provenance.source_object_id.as_ref().unwrap()
            ),
            Some(("idnotes".to_owned(), 1))
        );
    }
    let request =
        crate::seam::ModelRequest::text_only(messages, crate::prompt::ResponseFormatSpec::None);
    let policy = ModelEgressPolicy {
        destination: destination(),
        selected_source_tools: Default::default(),
        export_authorization_id: "export".into(),
        now_unix_ms: 1,
        byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: false,
    };
    policy.authorize_request(request).unwrap();
    crate::content_safety::retract_message_in_place(
        &mut session.conversation[0],
        crate::chat::SafetyRetractionKind::PolicyBlocked,
    );
    assert!(session.conversation[0].skill_bodies.is_empty());
}
