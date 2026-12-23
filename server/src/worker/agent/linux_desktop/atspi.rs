//! Bounded AT-SPI reads on the existing native executor, without enabling accessibility.
mod actions;
pub(crate) mod lifetime;
#[cfg(test)]
mod live_gtk;
use crate::worker::agent::{
    computer_use_broker::{CollectedUiNode, CollectedUiTree, ObservedApplication},
    native_ui_identity,
    ui_ancestors::{
        AncestorKind, FocusCandidate, Path as AncestorPath, PathPolicy, UiAncestorTuning,
        estimated_node_bytes,
    },
};
pub(crate) use actions::{apply_action, preflight_action};
use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    computer_use::{UiEnabledState, UiInspectParams, UiNodeLocation, UiTextSelection},
};
use std::{collections::HashSet, future::Future, time::Duration};
use zbus::{Connection, Proxy, zvariant::OwnedObjectPath};

type Object = (String, OwnedObjectPath);
type Result<T> = std::result::Result<T, AgentError>;
fn error(message: impl std::fmt::Display) -> AgentError {
    AgentError {
        kind: AgentErrorKind::SessionUnavailable,
        message: message.to_string(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

fn bounded<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(error)?;
    runtime.block_on(async {
        let limit = native_ui_identity::sample_deadline()
            .map_or(Duration::from_secs(6), |deadline| {
                deadline.saturating_duration_since(std::time::Instant::now())
            });
        tokio::time::timeout(limit, future)
            .await
            .map_err(|_| error("AT-SPI observation deadline exceeded"))?
    })
}

struct Bus {
    connection: Connection,
    id: String,
    desktop: super::DesktopIdentity,
}
struct Application {
    object: Object,
    pid: u32,
    started: u64,
    executable: String,
}

impl Bus {
    async fn connect() -> Result<Self> {
        let desktop = super::resolve().await.map_err(error)?;
        let session = Connection::session().await.map_err(error)?;
        let status = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Status")
            .await
            .map_err(error)?;
        if !status
            .get_property::<bool>("IsEnabled")
            .await
            .map_err(error)?
        {
            return Err(error(
                "Accessibility is disabled; enable it locally before using UI observation",
            ));
        }
        let locator = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")
            .await
            .map_err(error)?;
        let address: String = locator.call("GetAddress", &()).await.map_err(error)?;
        let connection = zbus::connection::Builder::address(address.as_str())
            .map_err(error)?
            .build()
            .await
            .map_err(error)?;
        let dbus = Proxy::new(
            &connection,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )
        .await
        .map_err(error)?;
        let id = dbus.call("GetId", &()).await.map_err(error)?;
        Ok(Self {
            connection,
            id,
            desktop,
        })
    }
    async fn proxy<'a>(&'a self, object: &'a Object) -> Result<Proxy<'a>> {
        Proxy::new(
            &self.connection,
            object.0.as_str(),
            object.1.as_str(),
            "org.a11y.atspi.Accessible",
        )
        .await
        .map_err(error)
    }
    async fn applications(&self) -> Result<Vec<Application>> {
        let root = (
            "org.a11y.atspi.Registry".into(),
            OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root").map_err(error)?,
        );
        let children: Vec<Object> = self
            .proxy(&root)
            .await?
            .call("GetChildren", &())
            .await
            .map_err(error)?;
        if children.len() > 256 {
            return Err(error("AT-SPI application catalog exceeds its bound"));
        }
        let dbus = Proxy::new(
            &self.connection,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )
        .await
        .map_err(error)?;
        let mut apps = Vec::new();
        for (name, path) in children {
            let owner: String = dbus.call("GetNameOwner", &(&name,)).await.map_err(error)?;
            let uid: u32 = dbus
                .call("GetConnectionUnixUser", &(&owner,))
                .await
                .map_err(error)?;
            if uid != self.desktop.uid {
                continue;
            }
            let pid: u32 = dbus
                .call("GetConnectionUnixProcessID", &(&owner,))
                .await
                .map_err(error)?;
            let (executable, started) = process(pid)?;
            apps.push(Application {
                object: (owner, path),
                pid,
                started,
                executable,
            });
        }
        Ok(apps)
    }
    async fn unchanged(&self) -> Result<()> {
        if super::resolve().await.map_err(error)? != self.desktop {
            return Err(error("Desktop changed during AT-SPI observation"));
        }
        Ok(())
    }
}

pub(in crate::worker::agent) fn process_matches(pid: u32, started: u64) -> Option<bool> {
    if unsafe { libc::kill(pid as i32, 0) } != 0 {
        return (std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
            .then_some(false);
    }
    process(pid).ok().map(|(_, actual)| actual == started)
}

pub(in crate::worker::agent) fn process_start(pid: u32) -> Option<u64> {
    process(pid).ok().map(|(_, started)| started)
}

#[test]
fn process_start_matches_the_same_user_application_catalog() {
    let pid = std::process::id();
    assert_eq!(process_start(pid), Some(process(pid).unwrap().1));
    assert_eq!(process_start(u32::MAX), None);
}

fn process(pid: u32) -> Result<(String, u64)> {
    use std::os::unix::fs::MetadataExt;
    let root = format!("/proc/{pid}");
    if std::fs::metadata(&root).map_err(error)?.uid() != unsafe { libc::geteuid() } {
        return Err(error("AT-SPI process belongs to another user"));
    }
    let executable = std::fs::read_link(format!("{root}/exe"))
        .map_err(error)?
        .to_string_lossy()
        .into_owned();
    let stat = std::fs::read_to_string(format!("{root}/stat")).map_err(error)?;
    let started = stat
        .rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().nth(19))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| error("AT-SPI process identity unavailable"))?;
    Ok((executable, started))
}

pub(in crate::worker::agent) fn running_applications() -> Result<Vec<ObservedApplication>> {
    native_ui_identity::run(|| {
        bounded(async {
            let bus = Bus::connect().await?;
            let epoch = lifetime::epoch(&bus.id)?;
            let applications = bus
                .applications()
                .await?
                .into_iter()
                .map(|app| ObservedApplication {
                    // No native window handle is available or used by this provider.
                    window_handle: 0,
                    scoped_window_id: None,
                    window_title: None,
                    process_id: app.pid,
                    image_path: app.executable,
                    process_started_at: Some(app.started),
                })
                .collect();
            bus.unchanged().await?;
            if lifetime::epoch(&bus.id)? != epoch {
                return Err(error(
                    "AT-SPI application catalog changed during inspection",
                ));
            }
            Ok(applications)
        })
    })
}

pub(in crate::worker::agent) fn application_by_pid(pid: u32) -> Result<ObservedApplication> {
    running_applications()?
        .into_iter()
        .find(|app| app.process_id == pid)
        .ok_or_else(|| error("Selected AT-SPI application is unavailable"))
}

const DEFUNCT: usize = 6;
const EDITABLE: usize = 7;
const ENABLED: usize = 8;
const FOCUSED: usize = 12;
const SELECTABLE: usize = 22;
const SELECTED: usize = 23;
const SHOWING: usize = 25;
const STALE: usize = 27;
const READ_ONLY: usize = 43;

fn enabled_state(states: &[u32]) -> UiEnabledState {
    if states.is_empty() || state(states, STALE) || state(states, DEFUNCT) {
        UiEnabledState::Unknown
    } else {
        UiEnabledState::from_bool(state(states, ENABLED))
    }
}

#[test]
fn atspi_enabled_is_independent_of_sensitive_and_showing() {
    const SENSITIVE: usize = 24;
    use UiEnabledState::*;
    assert_eq!(enabled_state(&[]), Unknown);
    for other in [
        0,
        1 << SENSITIVE,
        1 << SHOWING,
        (1 << SHOWING) | (1 << SENSITIVE),
    ] {
        assert_eq!(enabled_state(&[other, 0]), Disabled);
        let enabled = other | (1 << ENABLED);
        assert_eq!(enabled_state(&[enabled, 0]), Enabled);
        for bad in [DEFUNCT, STALE] {
            assert_eq!(enabled_state(&[enabled | (1 << bad), 0]), Unknown);
        }
    }
}

fn state(states: &[u32], index: usize) -> bool {
    states
        .get(index / 32)
        .is_some_and(|bits| bits & (1 << (index % 32)) != 0)
}

// AT-SPI stores CHECKED (4) in word zero and INDETERMINATE (32) in word
// one. Never interpret a missing word, STALE (27) or a mixed value as off.
fn checked(states: &[u32]) -> Option<bool> {
    (states.len() >= 2 && !state(states, STALE) && !state(states, 32)).then(|| state(states, 4))
}

#[test]
fn toggle_state_rejects_mixed_stale_and_missing_native_bits() {
    assert_eq!(checked(&[0, 0]), Some(false));
    assert_eq!(checked(&[1 << 4, 0]), Some(true));
    assert_eq!(checked(&[1 << 4, 1]), None);
    assert_eq!(checked(&[1 << 27, 0]), None);
    assert_eq!(checked(&[0]), None);
}

async fn text_proxy<'a>(bus: &'a Bus, object: &'a Object) -> zbus::Result<Proxy<'a>> {
    zbus::proxy::Builder::new(&bus.connection)
        .destination(object.0.as_str())?
        .path(object.1.as_str())?
        .interface("org.a11y.atspi.Text")?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
}

fn focus_and_selection(states: &[u32], exact: bool) -> (Option<bool>, Option<bool>) {
    if states.len() < 2 || state(states, STALE) || state(states, DEFUNCT) {
        return (None, None);
    }
    let focused = state(states, FOCUSED);
    let selected = state(states, SELECTED);
    (
        (focused || exact).then_some(focused),
        (selected || (exact && state(states, SELECTABLE))).then_some(selected),
    )
}

fn text_editability(states: &[u32]) -> Option<bool> {
    match (state(states, EDITABLE), state(states, READ_ONLY)) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }
}

async fn text_selection(bus: &Bus, object: &Object) -> Option<UiTextSelection> {
    let proxy = text_proxy(bus, object).await.ok()?;
    let count: i32 = proxy.call("GetNSelections", &()).await.ok()?;
    if count == 0 {
        // An empty selection list by itself does not prove an insertion point.
        return (proxy.get_property::<i32>("CaretOffset").await.ok()? >= 0)
            .then_some(UiTextSelection::Caret);
    }
    for index in 0..count.min(16) {
        let (start, end): (i32, i32) = proxy.call("GetSelection", &(index,)).await.ok()?;
        if start >= 0 && end > start {
            return Some(UiTextSelection::Range);
        }
    }
    None
}

#[test]
fn item_selection_and_focus_require_live_native_state() {
    let readonly = 1 << (READ_ONLY - 32);
    assert_eq!(text_editability(&[0, readonly]), Some(false));
    assert_eq!(text_editability(&[1 << EDITABLE, 0]), Some(true));
    assert_eq!(text_editability(&[1 << EDITABLE, readonly]), None);
    assert_eq!(text_editability(&[0, 0]), None);
    let both = (1 << FOCUSED) | (1 << SELECTED);
    assert_eq!(
        focus_and_selection(&[both, 0], false),
        (Some(true), Some(true))
    );
    for bits in [1 << STALE, 1 << DEFUNCT] {
        assert_eq!(focus_and_selection(&[both | bits, 0], true), (None, None));
    }
    assert_eq!(focus_and_selection(&[both], true), (None, None));
    assert_eq!(focus_and_selection(&[0, 0], false), (None, None));
    assert_eq!(focus_and_selection(&[0, 0], true), (Some(false), None));
    assert_eq!(
        focus_and_selection(&[1 << SELECTABLE, 0], true),
        (Some(false), Some(false))
    );
}

fn container_kind(role: &str) -> Option<AncestorKind> {
    match role {
        "frame" | "dialog" | "window" | "alert" => Some(AncestorKind::Boundary),
        "list" | "list box" | "table" | "tree" | "tree table" => Some(AncestorKind::Collection),
        "panel" | "grouping" | "section" => Some(AncestorKind::Group),
        _ => None,
    }
}

#[test]
fn ui_ancestors_recognize_atspi_collections_and_exclude_controls() {
    assert_eq!(container_kind("dialog"), Some(AncestorKind::Boundary));
    assert_eq!(container_kind("tree table"), Some(AncestorKind::Collection));
    assert_eq!(container_kind("push button"), None);
}

pub(in crate::worker::agent) fn collect(
    pid: u32,
    executable: String,
    started: Option<u64>,
    params: UiInspectParams,
    selection: Option<String>,
    matcher: crate::worker::agent::computer_use_broker::UiMatcher,
    tuning: UiAncestorTuning,
) -> Result<CollectedUiTree> {
    native_ui_identity::run(move || {
        bounded(async move {
            let bus = Bus::connect().await?;
            let epoch = lifetime::epoch(&bus.id)?;
            let app = bus
                .applications()
                .await?
                .into_iter()
                .find(|app| {
                    app.pid == pid && app.executable == executable && Some(app.started) == started
                })
                .ok_or_else(|| error("AT-SPI application identity changed"))?;
            // Keep explicit `selection` (window/root boundary) separate from `query.element_id`
            // so search filters never escape an approved window boundary.
            let mut found_selection = selection.is_none();
            let mut found_target = false;
            let mut stack = vec![(
                app.object.clone(),
                0u16,
                None,
                found_selection,
                false,
                false,
                AncestorPath::<String>::default(),
            )];
            let mut seen = HashSet::new();
            let mut nodes = Vec::new();
            let mut bytes = 0usize;
            let mut read_bytes = 0usize;
            let mut visited = 0usize;
            let mut truncated = false;
            let path = PathPolicy::for_read(&params, tuning);
            let mut focus = FocusCandidate::default();
            while let Some((
                object,
                depth,
                parent_index,
                in_selection,
                in_menu,
                inside_window,
                ancestors,
            )) = stack.pop()
            {
                if object.0 != app.object.0 || !seen.insert(object.clone()) {
                    continue;
                }
                if params.wait.is_some()
                    && (visited >= params.max_nodes as usize
                        || native_ui_identity::sample_deadline()
                            .is_some_and(|deadline| std::time::Instant::now() >= deadline))
                {
                    truncated = true;
                    break;
                }
                visited += 1;
                if visited > 4096 || nodes.len() >= params.max_nodes.min(512) as usize {
                    truncated = true;
                    break;
                }
                let accessible = bus.proxy(&object).await?;
                let states: Vec<u32> = accessible.call("GetState", &()).await.map_err(error)?;
                read_bytes += states.len() * 4;
                if params.wait.is_some() && read_bytes >= params.max_bytes as usize {
                    truncated = true;
                    break;
                }
                if state(&states, DEFUNCT) {
                    truncated |= params.wait.is_some();
                    continue;
                }
                let role: String = accessible.call("GetRoleName", &()).await.map_err(error)?;
                let protected = role == "password text";
                let name = if protected {
                    None
                } else {
                    let raw = accessible
                        .get_property::<String>("Name")
                        .await
                        .map_err(error)?;
                    if params.wait.is_some() && raw.chars().count() > 1024 {
                        truncated = true;
                    }
                    Some(raw.chars().take(1024).collect::<String>())
                };
                read_bytes += role.len() + name.as_ref().map_or(0, String::len);
                if params.wait.is_some() && read_bytes >= params.max_bytes as usize {
                    truncated = true;
                    break;
                }
                let fingerprint = serde_json::to_string(&(
                    bus.desktop.binding(),
                    &bus.id,
                    &object.0,
                    app.pid,
                    app.started,
                    object.1.as_str(),
                    epoch,
                ))
                .map_err(error)?;
                let selected_root = selection
                    .as_ref()
                    .is_some_and(|selected| selected == &fingerprint);
                found_selection |= selected_root;
                let selected = in_selection || selected_root;
                let depth = if selected_root { 0 } else { depth };
                let in_menu = in_menu
                    || matches!(
                        role.as_str(),
                        "menu" | "menu bar" | "menu item" | "check menu item" | "radio menu item"
                    );
                let scope_match = match params.scope {
                    desk_agent_protocol::computer_use::UiInspectScope::All => true,
                    desk_agent_protocol::computer_use::UiInspectScope::Content => !in_menu,
                    desk_agent_protocol::computer_use::UiInspectScope::Menus => in_menu,
                };
                found_target = params.element_only
                    && crate::worker::agent::computer_use_broker::ui_target_matches(
                        selected,
                        params.query.as_ref(),
                        |id| id == fingerprint,
                    );
                let matches = crate::worker::agent::computer_use_broker::ui_query_matches_fields(
                    &matcher,
                    params.query.as_ref(),
                    &role,
                    name.as_deref(),
                    None,
                    Some(&fingerprint),
                );
                let (focused, item_selected) = focus_and_selection(&states, params.element_only);
                let focus_matches = !params.focused_only || focused == Some(true);
                let mut next_parent = parent_index;
                let window = matches!(role.as_str(), "frame" | "dialog" | "window");
                let ancestors = if selected_root && (!found_target || !inside_window || window) {
                    AncestorPath::default()
                } else {
                    ancestors
                };
                let in_scope = selected && scope_match && (depth == 0 || state(&states, SHOWING));
                let emit = in_scope && matches && focus_matches;
                let attach =
                    in_scope && !emit && path.attach_focus && focused == Some(true) && !protected;
                if emit || attach {
                    let supported_actions =
                        match actions::supported(&bus, &object, &role, &states).await {
                            Ok(actions) => actions,
                            Err(_) if attach => Vec::new(),
                            Err(err) => return Err(err),
                        };
                    let toggle_state = match role.as_str() {
                        "check box" | "toggle button" | "check menu item" if !protected => {
                            checked(&states)
                        }
                        _ => None,
                    };
                    let text_target = params.wait.is_none()
                        && focused == Some(true)
                        && !protected
                        && matches!(
                            role.as_str(),
                            "text" | "entry" | "paragraph" | "document text" | "combo box"
                        );
                    let text_selection = if text_target {
                        text_selection(&bus, &object).await
                    } else {
                        None
                    };
                    let (ancestor_path, containers) =
                        ancestors.project(path.tuning, |id| Some(id.clone()));
                    let mut node = CollectedUiNode {
                        ancestors: containers,
                        location: UiNodeLocation::default(),
                        window_fingerprint: None,
                        is_collection: false,
                        collapsed_children: 0,
                        native_id: None,
                        parent_index: if params.focused_only {
                            None
                        } else {
                            parent_index
                        },
                        role: role.clone(),
                        name: name.clone(),
                        value: None,
                        is_protected: protected,
                        enabled: enabled_state(&states),
                        toggle_state,
                        range: None,
                        expansion: None,
                        focused: focused.filter(|_| !protected),
                        selected: item_selected.filter(|_| !protected),
                        text_selection,
                        editable: if text_target {
                            text_editability(&states)
                        } else {
                            None
                        },
                        supported_actions,
                        ancestor_path,
                        fingerprint: fingerprint.clone(),
                    };
                    if attach {
                        focus.observe(node);
                    } else {
                        bytes += if params.wait.is_some() {
                            serde_json::to_vec(&node).map_err(error)?.len()
                        } else {
                            estimated_node_bytes(&mut node, params.max_bytes as usize + 1)
                        };
                        if bytes > params.max_bytes as usize {
                            truncated = true;
                            break;
                        }
                        next_parent = Some(nodes.len() as u32);
                        nodes.push(node);
                        if params.focused_only {
                            break;
                        }
                    }
                }
                if found_target {
                    break;
                }
                // A direct target may inherit ancestors only within its enclosing window.
                let child_ancestors = if path.tuning.max_ancestor_depth == 0
                    || protected
                    || role == "application"
                    || (!selected && (window || !inside_window || !params.element_only))
                {
                    AncestorPath::default()
                } else {
                    let kind = if selected_root {
                        None
                    } else {
                        container_kind(&role)
                    };
                    ancestors.extend(
                        fingerprint,
                        &role,
                        name.as_deref(),
                        kind.filter(|k| {
                            *k != AncestorKind::Group
                                || name.as_ref().is_some_and(|s| !s.trim().is_empty())
                        })
                        .or_else(|| (emit || attach).then_some(AncestorKind::Matched)),
                    )
                };
                if ((!selected && depth < 32) || (selected && depth < params.max_depth.min(32)))
                    && !protected
                {
                    let children: Vec<Object> =
                        accessible.call("GetChildren", &()).await.map_err(error)?;
                    if children.len() > 4096 {
                        truncated = true;
                        continue;
                    }
                    for child in children.into_iter().rev() {
                        stack.push((
                            child,
                            depth + 1,
                            next_parent,
                            selected,
                            in_menu,
                            inside_window || window,
                            child_ancestors.clone(),
                        ));
                    }
                } else if params.wait.is_some() && !protected {
                    let count: i32 = accessible.get_property("ChildCount").await.map_err(error)?;
                    truncated |= count != 0;
                }
            }
            if !truncated
                && ((!found_selection && params.wait.is_some())
                    || (!found_target && params.element_only))
            {
                return Err(error("AT-SPI target changed during observation"));
            }
            if process(pid)? != (app.executable, app.started) {
                return Err(error("AT-SPI application restarted during inspection"));
            }
            bus.unchanged().await?;
            if lifetime::epoch(&bus.id)? != epoch {
                return Err(error("AT-SPI tree changed during inspection"));
            }
            Ok(CollectedUiTree {
                application_state: None,
                focus_node: focus.finish(),
                nodes,
                visited: visited as u32,
                read_bytes: (read_bytes as u32).min(params.max_bytes),
                truncated,
            })
        })
    })
}
