//! Additional observation context is admitted only after the original receipt fits.
use super::super::ui_ancestors::{Ancestor, AncestorKind};
use super::*;
use UiContextItem::{Ancestor as Range, Focus, Node};
use desk_agent_protocol::computer_use::{
    ApplicationState, UiContextAncestor, UiContextEdge, UiContextItem, UiInspectScope,
};
use std::collections::HashSet;

pub(super) struct NodePath {
    identity: String,
    labels: Vec<String>,
    ancestors: Vec<Ancestor>,
}

impl NodePath {
    pub(super) fn take(node: &mut CollectedUiNode, defer_labels: bool) -> Self {
        Self {
            identity: node.fingerprint.clone(),
            labels: if defer_labels {
                std::mem::take(&mut node.ancestor_path)
            } else {
                vec![]
            },
            ancestors: std::mem::take(&mut node.ancestors),
        }
    }
}

pub(super) struct ObservationContext<'a> {
    pub(super) params: &'a UiInspectParams,
    pub(super) application: &'a ObservedApplication,
    pub(super) incarnation: &'a str,
    pub(super) byte_limit: usize,
    pub(super) tuning: UiAncestorTuning,
    pub(super) root: Option<&'a str>,
}

impl ObservationContext<'_> {
    fn fits(&self, output: &UiInspectOutput) -> bool {
        inspect_output_serialized_len(output).is_ok_and(|n| n <= self.byte_limit)
            && serde_json::to_vec(output).is_ok_and(|v| {
                v.len() <= desk_diagnose_core::conversation_attachment::MAX_JSON_BYTES
            })
    }

    fn slots(&self, output: &UiInspectOutput) -> usize {
        (self.params.max_nodes as usize).saturating_sub(
            output.nodes.len()
                + output.retirements.len()
                + usize::from(output.focus_node.is_some()),
        )
    }
}

impl ComputerUseBroker {
    pub(super) fn resolve_inspection_root(
        &self,
        root: &ObjectRef,
    ) -> Result<ResolvedObject, AgentError> {
        if root.object_kind == ObjectKind::UiElement && root.token.starts_with("scope-") {
            self.resolve_stored(root)
        } else {
            self.resolve_ref(root)
        }
    }

    pub(super) fn project_control(
        &self,
        mut node: CollectedUiNode,
        application: &ObservedApplication,
        snapshot_id: &str,
        incarnation: &str,
    ) -> Result<UiNodeProjection, AgentError> {
        if let Some(fingerprint) = node.window_fingerprint.take() {
            node.location.window = Some(self.issue_ref(
                snapshot_id,
                incarnation,
                ObjectKind::Window,
                ResolvedObject::Window {
                    process_id: application.process_id,
                    scoped_window_id: application.scoped_window_id,
                    image_path: application.image_path.clone(),
                    fingerprint,
                },
            )?);
        }
        let collapsed_children = node.collapsed_children;
        let object_ref = self.issue_ref(
            snapshot_id,
            incarnation,
            ObjectKind::UiElement,
            ResolvedObject::UiElement {
                process_id: application.process_id,
                scoped_window_id: application.scoped_window_id,
                image_path: application.image_path.clone(),
                fingerprint: node.fingerprint,
            },
        )?;
        Ok(UiNodeProjection {
            location: node.location,
            application_state: None,
            element_id: Some(object_ref.token.clone()),
            collapsed_children,
            ancestor_path: node.ancestor_path,
            native_id: node.native_id,
            object_ref,
            parent_index: node.parent_index,
            role: node.role,
            name: node.name,
            value: node.value,
            is_protected: node.is_protected,
            enabled: node.enabled,
            toggle_state: node.toggle_state,
            focused: node.focused,
            selected: node.selected,
            text_selection: node.text_selection,
            editable: node.editable,
            supported_actions: node.supported_actions,
        })
    }

    pub(super) fn attach_ui_context(
        &self,
        output: &mut UiInspectOutput,
        mut paths: Vec<NodePath>,
        focus: Option<Box<CollectedUiNode>>,
        state: Option<ApplicationState>,
        ctx: ObservationContext<'_>,
    ) {
        if let Some(state) = state {
            output.application_state = Some(state);
            if !ctx.fits(output) {
                output.application_state = None;
            }
        }
        let params = ctx.params;
        let exact = params.element_only
            || params
                .query
                .as_ref()
                .is_some_and(|q| q.element_id.is_some());
        if !exact
            && !params.focused_only
            && ctx.slots(output) > 0
            && !output.nodes.iter().any(|node| node.focused == Some(true))
            && let Some(mut f) = focus
            && !f.is_protected
            && f.focused == Some(true)
            && !paths.iter().any(|p| p.identity == f.fingerprint)
        {
            f.parent_index = None;
            f.collapsed_children = 0;
            let path = NodePath::take(&mut f, true);
            if let Ok(node) =
                self.project_control(*f, ctx.application, &output.snapshot_id, ctx.incarnation)
            {
                output.focus_node = Some(Box::new(node));
                if ctx.fits(output) {
                    paths.push(path);
                } else {
                    output.focus_node = None;
                }
            }
        }
        let max = ctx.tuning.max_context_ancestors as usize;
        if max > 0
            && params.scope == UiInspectScope::Content
            && (exact
                || params.focused_only
                || params.query.as_ref().is_some_and(|q| q.has_filters()))
            && paths.iter().any(|p| !p.ancestors.is_empty())
        {
            self.attach_ranges(output, &paths, &ctx);
        }
        // Labels are optional. Never let a longer device path displace a hit.
        if paths.iter().any(|p| !p.labels.is_empty()) {
            let apply = |out: &mut UiInspectOutput, limit: usize| {
                for (node, path) in out
                    .nodes
                    .iter_mut()
                    .chain(out.focus_node.as_deref_mut())
                    .zip(&paths)
                {
                    node.ancestor_path =
                        path.labels[path.labels.len().saturating_sub(limit)..].to_vec();
                }
            };
            let mut limit = ctx.tuning.max_ancestor_labels as usize;
            while limit > 0 {
                apply(output, limit);
                if ctx.fits(output) {
                    return;
                }
                limit /= 2;
            }
            apply(output, 0);
        }
    }

    fn attach_ranges(
        &self,
        output: &mut UiInspectOutput,
        paths: &[NodePath],
        ctx: &ObservationContext<'_>,
    ) {
        use sha2::{Digest, Sha256};
        let snapshot = self.identity_snapshot();
        let selected = select(paths, &output.nodes, ctx);
        let limit = ctx.slots(output).min(selected.len());
        let projected: Vec<_> = selected
            .iter()
            .take(limit)
            .map(|a| {
                let token = format!(
                    "scope-{:x}",
                    Sha256::digest(
                        format!(
                            "{snapshot}:{}:{:?}:{}",
                            ctx.application.process_id,
                            ctx.application.scoped_window_id,
                            a.fingerprint
                        )
                        .as_bytes()
                    )
                );
                UiContextAncestor {
                    object_ref: ObjectRef {
                        token,
                        object_kind: ObjectKind::UiElement,
                        snapshot_id: snapshot.clone(),
                        expires_at: String::new(),
                    },
                    role: a.role.clone(),
                    name: a.name.clone(),
                }
            })
            .collect();
        // Prefer the full selection, then find the largest remaining priority prefix.
        let mut low = 0;
        let mut high = limit;
        let mut size = limit;
        loop {
            output.context_ancestors = projected[..size].to_vec();
            output.context_edges = edges(paths, &output.nodes, &selected[..size]);
            if ctx.fits(output) {
                if size == high {
                    break;
                }
                low = size;
            } else if size > 0 {
                high = size - 1;
            } else {
                output.context_edges.clear();
                return;
            }
            size = low + (high - low).div_ceil(2);
        }
        if size == 0 {
            return;
        }
        // These scoped identities are not registered for actions or element_id reads.
        if let Ok(mut objects) = self.objects.lock() {
            let keys: Vec<_> = output
                .context_ancestors
                .iter()
                .map(|a| reference_storage_key(&a.object_ref.token, &snapshot))
                .collect();
            let extra = keys.iter().filter(|k| !objects.contains_key(*k)).count();
            if objects.len() + extra <= MAX_OBJECT_REFS {
                for (key, ancestor) in keys.into_iter().zip(&selected) {
                    objects.entry(key).or_insert_with(|| StoredObject {
                        snapshot_id: snapshot.clone(),
                        object_kind: ObjectKind::UiElement,
                        expires_at: None,
                        incarnation: ctx.incarnation.to_owned(),
                        resolved: ResolvedObject::UiElement {
                            process_id: ctx.application.process_id,
                            scoped_window_id: ctx.application.scoped_window_id,
                            image_path: ctx.application.image_path.clone(),
                            fingerprint: ancestor.fingerprint.clone(),
                        },
                    });
                }
                return;
            }
        }
        output.context_ancestors.clear();
        output.context_edges.clear();
    }
}

fn item(index: usize, n: usize) -> UiContextItem {
    if index < n { Node(index as u32) } else { Focus }
}

fn select<'a>(
    paths: &'a [NodePath],
    nodes: &[UiNodeProjection],
    ctx: &ObservationContext<'_>,
) -> Vec<&'a Ancestor> {
    use AncestorKind::{Boundary, Collection, Group};
    let mut named = HashMap::new();
    let mut known: HashSet<&str> = paths.iter().map(|p| p.identity.as_str()).collect();
    known.extend(ctx.root);
    let mut choices = Vec::with_capacity(paths.len());
    for (i, path) in paths.iter().enumerate() {
        let nearest = |kind| path.ancestors.iter().rev().find(|a| a.kind == kind);
        let group = nearest(Group).filter(|a| a.name.is_some() && i < nodes.len());
        if let Some(group) = group {
            let node = &nodes[i];
            let names = named
                .entry((&node.role, &node.name, node.parent_index))
                .or_insert_with(HashSet::new);
            names.insert(&group.name);
        }
        choices.push([nearest(Boundary), group, nearest(Collection)]);
    }
    let mut ranked = Vec::new();
    for rank in 0..3 {
        for (i, items) in choices.iter().enumerate() {
            let Some(a) = items[rank] else { continue };
            if rank == 1 {
                let node = &nodes[i];
                if named[&(&node.role, &node.name, node.parent_index)].len() < 2 {
                    continue;
                }
            }
            if known.insert(&a.fingerprint) {
                ranked.push(a);
            }
        }
    }

    // A matched parent can carry context beyond its child's native lookup depth.
    // Charge each candidate to all paths that inherit it in the displayed tree.
    let mut parents: HashMap<_, _> = nodes
        .iter()
        .enumerate()
        .filter_map(|(i, n)| Some((Node(i as u32), Node(n.parent_index?))))
        .collect();
    parents.extend(
        edges(paths, nodes, &ranked)
            .into_iter()
            .map(|e| (e.child, e.parent)),
    );
    let mut branches = vec![Vec::new(); ranked.len()];
    for i in 0..paths.len() {
        let mut child = item(i, nodes.len());
        for _ in 0..parents.len() {
            let Some(&parent) = parents.get(&child) else {
                break;
            };
            if let Range(index) = parent {
                branches[index as usize].push(i);
            }
            child = parent;
        }
    }
    let mut counts = vec![0u32; paths.len()];
    let mut selected = Vec::new();
    for (a, affected) in ranked.into_iter().zip(branches) {
        if affected.is_empty()
            || affected
                .iter()
                .any(|&k| counts[k] >= ctx.tuning.max_context_ancestors)
        {
            continue;
        }
        for k in affected {
            counts[k] += 1;
        }
        selected.push(a);
    }
    selected
}

fn edges(
    paths: &[NodePath],
    nodes: &[UiNodeProjection],
    selected: &[&Ancestor],
) -> Vec<UiContextEdge> {
    let mut ids: HashMap<_, _> = paths
        .iter()
        .enumerate()
        .map(|(i, p)| (p.identity.as_str(), item(i, nodes.len())))
        .collect();
    ids.extend(
        selected
            .iter()
            .enumerate()
            .map(|(i, a)| (a.fingerprint.as_str(), Range(i as u32))),
    );
    let mut edges = Vec::new();
    let mut linked = HashSet::new();
    for (i, path) in paths.iter().enumerate() {
        let mut child = item(i, nodes.len());
        let fallback = nodes.get(i).and_then(|n| n.parent_index).map(Node);
        let mut add = |child, parent| {
            if child != parent
                && !matches!((child, parent), (Node(_), Node(_)))
                && linked.insert(child)
            {
                edges.push(UiContextEdge { child, parent });
            }
        };
        for a in path.ancestors.iter().rev() {
            let Some(&parent) = ids.get(a.fingerprint.as_str()) else {
                continue;
            };
            add(child, parent);
            child = parent;
            if Some(parent) == fallback {
                break;
            }
        }
        if let Some(parent) = fallback
            && matches!(child, Range(_))
        {
            add(child, parent);
        }
    }
    edges
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::{UiEnabledState, UiTextSelection};

    fn ancestor(id: &str, kind: AncestorKind) -> Ancestor {
        Ancestor {
            fingerprint: id.into(),
            role: format!("{kind:?}"),
            name: (kind != AncestorKind::Boundary).then(|| id.to_owned()),
            kind,
        }
    }

    fn node(id: &str, focused: bool) -> CollectedUiNode {
        CollectedUiNode {
            ancestors: vec![ancestor("popover", AncestorKind::Boundary)],
            location: Default::default(),
            window_fingerprint: None,
            is_collection: false,
            collapsed_children: 0,
            ancestor_path: vec!["Window".into()],
            native_id: None,
            parent_index: None,
            role: "TextField".into(),
            name: Some("Title".into()),
            value: None,
            is_protected: false,
            enabled: UiEnabledState::Enabled,
            toggle_state: None,
            focused: focused.then_some(true),
            selected: None,
            text_selection: focused.then_some(UiTextSelection::Range),
            editable: None,
            supported_actions: vec![],
            fingerprint: id.into(),
        }
    }

    fn observe(
        broker: &ComputerUseBroker,
        hits: Vec<CollectedUiNode>,
        focus: Option<CollectedUiNode>,
        tuning: UiAncestorTuning,
        max_nodes: u32,
        bytes: usize,
    ) -> UiInspectOutput {
        let params: UiInspectParams = serde_json::from_value(serde_json::json!({
            "query":{"query":"Title"},"max_depth":1,"max_nodes":max_nodes,"max_bytes":bytes
        }))
        .unwrap();
        let app = ObservedApplication {
            process_id: 1,
            window_handle: 0,
            scoped_window_id: None,
            window_title: None,
            image_path: "calendar".into(),
            process_started_at: Some(1),
        };
        let incarnation = broker.activate_session_for_tests();
        let ctx = ObservationContext {
            params: &params,
            application: &app,
            incarnation: &incarnation,
            byte_limit: bytes,
            tuning,
            root: None,
        };
        let mut paths = Vec::new();
        let nodes = hits
            .into_iter()
            .map(|mut n| {
                paths.push(NodePath::take(&mut n, true));
                broker
                    .project_control(n, &app, "sample", &incarnation)
                    .unwrap()
            })
            .collect();
        let mut output = UiInspectOutput {
            application_token: Some("app".into()),
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::MacosAccessibility,
                version: "1".into(),
            },
            snapshot_id: "sample".into(),
            nodes,
            owner_selectable_windows: vec![],
            retirements: vec![],
            truncated: false,
            application_state: None,
            wait: None,
            focus_node: None,
            context_ancestors: vec![],
            context_edges: vec![],
        };
        broker.attach_ui_context(
            &mut output,
            paths,
            focus.map(Box::new),
            Some(ApplicationState::Foreground),
            ctx,
        );
        output
    }

    #[test]
    fn focus_and_hits_share_a_query_only_range_without_changing_hit_indices() {
        let broker = ComputerUseBroker::new();
        let ui = observe(
            &broker,
            vec![node("save", false)],
            Some(node("title", true)),
            Default::default(),
            3,
            8192,
        );
        assert_eq!(ui.nodes.len(), 1);
        assert_eq!(ui.nodes[0].parent_index, None);
        assert_eq!(
            ui.focus_node.as_ref().unwrap().text_selection,
            Some(UiTextSelection::Range)
        );
        assert_eq!(ui.context_ancestors.len(), 1);
        assert_eq!(
            ui.context_edges,
            [
                UiContextEdge {
                    child: Node(0),
                    parent: Range(0)
                },
                UiContextEdge {
                    child: Focus,
                    parent: Range(0)
                }
            ]
        );
        let root = &ui.context_ancestors[0].object_ref;
        assert!(broker.resolve_inspection_root(root).is_ok());
        assert!(broker.resolve_ref(root).is_err());
        assert!(broker.resolve_ui_identity(&root.token).is_err());
        assert!(broker.resolve_ref(&ui.nodes[0].object_ref).is_ok());
        let again = observe(
            &broker,
            vec![node("title", true)],
            Some(node("title", true)),
            Default::default(),
            3,
            8192,
        );
        assert!(again.focus_node.is_none());
        assert_eq!(again.context_ancestors[0].object_ref, *root);
    }

    #[test]
    fn matched_parent_and_child_share_one_display_path_budget() {
        let broker = ComputerUseBroker::new();
        let mut child = node("child", false);
        child.parent_index = Some(0);
        child.ancestors = vec![ancestor("items", AncestorKind::Collection)];
        for limit in [1, 2] {
            let ui = observe(
                &broker,
                vec![node("parent", false), child.clone()],
                None,
                UiAncestorTuning {
                    max_ancestor_depth: 1,
                    max_context_ancestors: limit,
                    ..Default::default()
                },
                8,
                8192,
            );
            assert_eq!(ui.nodes[1].parent_index, Some(0));
            assert_eq!(ui.context_ancestors.len(), limit as usize);
            assert_eq!(ui.context_ancestors[0].role, "Boundary");
            assert_eq!(ui.context_edges.len(), if limit == 1 { 1 } else { 3 });
        }
    }

    #[test]
    fn distinct_branches_use_budget_by_priority_and_keep_original_hits() {
        let broker = ComputerUseBroker::new();
        let hits = || {
            ["first", "second"]
                .map(|id| {
                    let mut n = node(id, false);
                    n.ancestors.extend([
                        ancestor(id, AncestorKind::Group),
                        ancestor(&format!("items-{id}"), AncestorKind::Collection),
                    ]);
                    n.fingerprint = format!("item-{id}");
                    n
                })
                .to_vec()
        };
        for (limit, count) in [(0, 0), (1, 1), (2, 3), (3, 5)] {
            let tuning = UiAncestorTuning {
                max_context_ancestors: limit,
                ..Default::default()
            };
            let ui = observe(&broker, hits(), None, tuning, 10, 8192);
            assert_eq!(ui.context_ancestors.len(), count);
            if limit == 2 {
                assert_eq!(ui.context_ancestors[1].role, "Group");
            }
            assert_eq!(ui.nodes.len(), 2);
            assert!(!ui.truncated);
        }
        let zero = observe(
            &broker,
            vec![],
            Some(node("edit", true)),
            Default::default(),
            2,
            8192,
        );
        assert!(zero.nodes.is_empty());
        assert_eq!(
            zero.context_edges,
            [UiContextEdge {
                child: Focus,
                parent: Range(0)
            }]
        );
        let full = observe(
            &broker,
            hits(),
            Some(node("edit", true)),
            Default::default(),
            2,
            8192,
        );
        assert!(full.focus_node.is_none() && full.context_ancestors.is_empty());
        let base = observe(
            &broker,
            hits(),
            None,
            UiAncestorTuning {
                max_ancestor_labels: 0,
                ..Default::default()
            },
            2,
            8192,
        );
        let bytes = inspect_output_serialized_len(&base).unwrap();
        let tight = observe(
            &broker,
            hits(),
            Some(node("edit", true)),
            Default::default(),
            10,
            bytes,
        );
        assert_eq!(tight, base);
    }
}
