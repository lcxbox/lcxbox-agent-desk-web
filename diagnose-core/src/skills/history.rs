//! Durable guidance belongs to the message that loaded it. Only the current
//! input's SkillState carries arguments, file access and execution state.
use super::*;
use crate::session::PersistedAgentSession;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Body {
    work: Option<String>,
    revision: u64,
    source: Source,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Source {
    Bundled(SkillSnapshot),
    Stored {
        usage: StoredUse,
        body: String,
        authored: Option<AuthoredNote>,
    },
}

pub(crate) type Prepared = BTreeMap<String, Vec<ChatMessage>>;

fn work(session: &PersistedAgentSession) -> Option<Option<&str>> {
    if session.scheduled_request.is_some()
        || !(session.owner_request_turn() || session.owner_proposal_resume())
    {
        return None;
    }
    owner_work(session)
}

// Admission precedes the new turn's trigger. Use the admitted source, not
// the origin of the previous turn, for an explicit owner selection.
fn owner_work(session: &PersistedAgentSession) -> Option<Option<&str>> {
    if !session.agent_role.is_main() || !personal_visible(session) {
        return None;
    }
    match session.agent_role.workbench_id() {
        Some(_) => session.agent_role.workbench_request_id().map(Some),
        None => Some(None),
    }
}

pub(super) fn reusable(entry: &StoredSkillEntry) -> bool {
    entry.execution_context == SkillExecutionContext::Inline && !entry.disable_model_invocation
}

impl Body {
    fn reference(&self) -> String {
        match &self.source {
            Source::Bundled(s) => format!("bundled/{}", s.name().unwrap_or_default()),
            Source::Stored { usage, .. } => usage.skill_ref.clone(),
        }
    }

    fn capture(
        session: &PersistedAgentSession,
        usage: &SkillUse,
        catalog: &SkillCatalog,
    ) -> Result<Option<Self>, AgentError> {
        let Some(work) = owner_work(session) else {
            return Ok(None);
        };
        let source = match usage {
            SkillUse::Bundled(snapshot) => {
                let info = snapshot.verify()?;
                if info.disable_model_invocation || !snapshot.body_loaded {
                    return Ok(None);
                }
                let mut s = snapshot.clone();
                s.loaded_resources.clear();
                s.resources.clear();
                if let SkillActivationKind::Explicit { arguments } = &mut s.activation {
                    *arguments = None;
                }
                Source::Bundled(s)
            }
            SkillUse::Stored(stored) => {
                if !stored.reusable
                    || !stored.body_loaded
                    || stored.fork_pending
                    || stored.fork_fallback.is_some()
                {
                    return Ok(None);
                }
                let entry = catalog.entry(&stored.skill_id).ok_or_else(invalid)?;
                if !reusable(entry) {
                    return Ok(None);
                }
                let content = catalog
                    .content(&stored.skill_id, stored.version)
                    .ok_or_else(invalid)?;
                let mut usage = stored.clone();
                usage.loaded_resources.clear();
                usage.activation = SkillActivationKind::ModelLoaded;
                usage.load_call_id = None;
                Source::Stored {
                    usage,
                    body: content.body.clone(),
                    authored: content.authored,
                }
            }
        };
        Ok(Some(Self {
            work: work.map(str::to_owned),
            revision: session.input_revision,
            source,
        }))
    }

    fn project(
        &self,
        id: &str,
        session: &PersistedAgentSession,
        catalog: &SkillCatalog,
        owner: Option<(&str, u64)>,
        destination: &DestinationIdentity,
    ) -> Result<Option<ChatMessage>, AgentError> {
        let active = session.skills.uses(self.revision);
        let mut messages = match &self.source {
            Source::Bundled(snapshot) => {
                let name = snapshot.name().ok_or_else(invalid)?;
                // Keep the current input's instructions in sync with its renderer
                // if the administrator disables OpenUI while it is running.
                let enabled = if name == "openui" && self.revision == session.input_revision {
                    crate::openui::supports_display(session)
                        && session.skills.openui_enabled(self.revision, catalog)
                } else {
                    catalog.bundled_enabled(name)
                };
                if !enabled {
                    return Ok(None);
                }
                let mut current = snapshot.clone();
                if let Some(original) = active.iter().find_map(|s| match s {
                    SkillUse::Bundled(s)
                        if s.fingerprint == snapshot.fingerprint
                            && s.activation.explicit_arguments().is_some() =>
                    {
                        Some(s)
                    }
                    _ => None,
                }) {
                    current.activation = original.activation.clone();
                }
                current.messages(Some(id), self.revision, owner, destination)?
            }
            Source::Stored {
                usage,
                body,
                authored,
            } => {
                if !catalog
                    .entry(&usage.skill_id)
                    .is_some_and(|entry| reusable(entry) && entry.scope == usage.scope)
                {
                    return Ok(None);
                }
                let mut current = usage.clone();
                if let Some(original) = active.iter().find_map(|s| match s {
                    SkillUse::Stored(s)
                        if s.skill_id == usage.skill_id
                            && s.version == usage.version
                            && s.activation.explicit_arguments().is_some() =>
                    {
                        Some(s)
                    }
                    _ => None,
                }) {
                    current.activation = original.activation.clone();
                }
                stored_messages(
                    Some(id),
                    self.revision,
                    &current,
                    &StoredSkillContent {
                        skill_id: usage.skill_id.clone(),
                        version: usage.version,
                        body: body.clone(),
                        authored: *authored,
                        resources: vec![],
                        assets: vec![],
                        allowed_tools: None,
                    },
                    owner,
                    destination,
                )?
            }
        };
        let mut message = messages.pop().ok_or_else(invalid)?;
        if message.role == ChatRole::System {
            message.role = ChatRole::SystemEvent;
        }
        Ok(Some(message))
    }
}

/// Called only when the input is actually admitted, never by a queue preview.
pub fn capture_explicit(
    session: &PersistedAgentSession,
    message: &mut ChatMessage,
    catalog: &SkillCatalog,
) -> Result<(), AgentError> {
    for usage in session.skills.uses(session.input_revision) {
        if let Some(body) = Body::capture(session, usage, catalog)? {
            message.skill_bodies.push(body);
        }
    }
    Ok(())
}

pub(crate) async fn capture_load(
    session: &PersistedAgentSession,
    seam: &dyn crate::seam::SessionSeam,
    usage: &SkillUse,
    catalog: &SkillCatalog,
) -> Result<Option<Body>, AgentError> {
    if work(session).is_none() {
        return Ok(None);
    }
    if let SkillUse::Stored(s) = usage
        && s.reusable
        && catalog.content(&s.skill_id, s.version).is_none()
        && catalog.entry(&s.skill_id).is_some_and(reusable)
    {
        let request = SkillCatalogRequest {
            include_personal: personal_visible(session),
            loaded: vec![(s.skill_id.clone(), s.version)],
        };
        let loaded = seam.skill_catalog(session, &request).await?;
        if !loaded.entry(&s.skill_id).is_some_and(reusable) {
            return Err(invalid());
        }
        return Body::capture(session, usage, &loaded);
    }
    Body::capture(session, usage, catalog)
}

pub(crate) fn archived_refs(messages: &[ChatMessage]) -> BTreeSet<(Option<String>, String)> {
    messages
        .iter()
        .filter(|m| m.safety_review_status.is_none())
        .flat_map(|m| &m.skill_bodies)
        .map(|body| (body.work.clone(), body.reference()))
        .collect()
}

/// Prepare source-labelled instructions once for all candidate history windows.
pub(crate) fn prepare(
    session: &PersistedAgentSession,
    catalog: &SkillCatalog,
    owner: Option<(&str, u64)>,
    destination: &DestinationIdentity,
) -> Result<(SkillState, Prepared), AgentError> {
    let mut state = session.skills.clone();
    let mut prepared = Prepared::new();
    let Some(work) = work(session) else {
        return Ok((state, prepared));
    };
    for source in &session.conversation {
        for (index, body) in source.skill_bodies.iter().enumerate() {
            if body.work.as_deref() != work {
                continue;
            }
            if body.revision == session.input_revision
                && let Some(i) = state.position(&body.reference())
            {
                match &mut state.uses[i] {
                    SkillUse::Bundled(s) => s.body_loaded = false,
                    SkillUse::Stored(s) => s.body_loaded = false,
                }
            }
            if matches!(
                source.safety_review_status,
                Some(crate::chat::MessageSafetyReviewStatus::Retracted(_))
            ) {
                continue;
            }
            let id = format!("skill-history-{}-{index}", source.message_id);
            if let Some(message) = body.project(&id, session, catalog, owner, destination)? {
                prepared
                    .entry(source.message_id.clone())
                    .or_default()
                    .push(message);
            }
        }
    }
    Ok((state, prepared))
}

/// Keep assistant calls and all their sibling results contiguous. Only raw
/// messages selected by the context planner may bring back instructions.
pub(crate) fn insert(history: &mut Vec<ChatMessage>, start: usize, prepared: &Prepared) {
    if prepared.is_empty() {
        return;
    }
    let tail = history.split_off(start);
    let mut pending = Vec::new();
    for mut message in tail {
        if !matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput) {
            history.append(&mut pending);
        }
        if let Some(items) = prepared.get(&message.message_id) {
            pending.extend(items.iter().cloned());
        }
        if !message.skill_bodies.is_empty() {
            message.prepared_context_cost = Default::default();
            message.skill_bodies.clear();
        }
        history.push(message);
    }
    history.append(&mut pending);
}

fn reload() -> AgentError {
    crate::subagent::invalid(
        "The referenced skill changed or its instructions left the session window. Ask the owner to reload it before using its files.",
    )
}

fn recent<'a>(
    session: &'a PersistedAgentSession,
    reference: &str,
) -> Result<Option<&'a Body>, AgentError> {
    let Some(work) = work(session) else {
        return Ok(None);
    };
    let matches =
        |r: &str| reference == r || (!reference.contains('/') && bare_name(r) == reference);
    if let Some(body) = session
        .conversation
        .iter()
        .rev()
        .filter(|m| m.safety_review_status.is_none())
        .flat_map(|m| m.skill_bodies.iter().rev())
        .find(|b| b.work.as_deref() == work && matches(&b.reference()))
    {
        return Ok(Some(body));
    }
    if session.archived_chunks.iter().any(|chunk| {
        chunk
            .skill_refs
            .iter()
            .any(|(w, r)| w.as_deref() == work && matches(r))
    }) {
        return Err(reload());
    }
    Ok(None)
}

fn check_bundle(s: &SkillSnapshot) -> Result<(), AgentError> {
    let now = SkillSnapshot::bundled_with_activation(
        s.name().ok_or_else(invalid)?,
        None,
        SkillActivationKind::Explicit { arguments: None },
        true,
    )
    .ok_or_else(reload)?;
    if now.fingerprint != s.fingerprint {
        return Err(reload());
    }
    Ok(())
}

pub(super) fn check_resource(
    session: &PersistedAgentSession,
    requested: &str,
    usage: &SkillUse,
    catalog: &SkillCatalog,
) -> Result<(), AgentError> {
    let reference = usage.skill_ref();
    if usage.body_loaded() {
        return match usage {
            SkillUse::Stored(s) if catalog.entry(&s.skill_id).is_some() => Ok(()),
            SkillUse::Bundled(s) if catalog.bundled_enabled(bare_name(&reference)) => {
                check_bundle(s)
            }
            _ => Err(reload()),
        };
    }
    let Some(body) = recent(session, requested)? else {
        return Ok(());
    };
    if body.reference() != reference {
        return Err(reload());
    }
    match (&body.source, usage) {
        (Source::Bundled(s), _) if catalog.bundled_enabled(bare_name(&reference)) => {
            check_bundle(s)
        }
        (Source::Stored { usage: old, .. }, SkillUse::Stored(s))
            if old.skill_id == s.skill_id
                && old.version == s.version
                && catalog.entry(&s.skill_id).is_some_and(|e| {
                    reusable(e)
                        && (e.version == s.version || body.revision == session.input_revision)
                }) =>
        {
            Ok(())
        }
        _ => Err(reload()),
    }
}

/// For cross-input writes the host resolves the current enabled target. Compare
/// that actual candidate with the instructions before showing any approval.
pub fn check_candidate(
    session: &PersistedAgentSession,
    requested: &str,
    id: &str,
    version: u64,
) -> Result<(), AgentError> {
    if let Some(current) = session
        .skills
        .uses(session.input_revision)
        .iter()
        .find(|s| {
            s.body_loaded()
                && (s.skill_ref() == requested
                    || (!requested.contains('/') && bare_name(&s.skill_ref()) == requested))
        })
    {
        return match current {
            SkillUse::Bundled(s) if current.skill_ref() == id => check_bundle(s),
            SkillUse::Stored(s) if s.skill_id == id && s.version == version => Ok(()),
            _ => Err(reload()),
        };
    }
    let Some(body) = recent(session, requested)? else {
        return Ok(());
    };
    match &body.source {
        Source::Bundled(s) if body.reference() == id => check_bundle(s),
        Source::Stored { usage, .. } if usage.skill_id == id && usage.version == version => Ok(()),
        _ => Err(reload()),
    }
}

pub(crate) fn bundled_names_in_history(
    session: &PersistedAgentSession,
    catalog: &SkillCatalog,
) -> BTreeSet<String> {
    let Some(scope) = work(session) else {
        return BTreeSet::new();
    };
    session
        .conversation
        .iter()
        .filter(|m| m.safety_review_status.is_none())
        .flat_map(|m| &m.skill_bodies)
        .filter_map(|body| match &body.source {
            Source::Bundled(s) if body.work.as_deref() == scope => s
                .name()
                .filter(|name| catalog.bundled_enabled(name))
                .map(str::to_owned),
            _ => None,
        })
        .collect()
}

pub(crate) fn cost(message: &ChatMessage, items: Option<&Prepared>) -> usize {
    items
        .and_then(|items| items.get(&message.message_id))
        .into_iter()
        .flatten()
        .map(crate::trim::model_context_cost)
        .sum()
}
