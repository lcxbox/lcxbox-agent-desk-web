//! Observation-local UI paths. Raw identities stay on the native executor.
use super::computer_use_broker::CollectedUiNode;
use desk_agent_protocol::computer_use::{UiInspectParams, UiInspectScope};
pub(crate) use desk_ipc_protocol::message::UiAncestorTuning;
use std::cell::OnceCell;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AncestorKind {
    Boundary,
    Collection,
    Group,
    Matched,
}

#[derive(Clone, Debug)]
pub(crate) struct Ancestor {
    pub(crate) fingerprint: String,
    pub(crate) role: String,
    pub(crate) name: Option<String>,
    pub(crate) kind: AncestorKind,
}

#[derive(Clone, Copy)]
pub(super) struct PathPolicy {
    pub(super) tuning: UiAncestorTuning,
    pub(super) attach_focus: bool,
}

impl PathPolicy {
    pub(super) fn for_read(params: &UiInspectParams, mut tuning: UiAncestorTuning) -> Self {
        let query = params.query.as_ref();
        let filtered = query.is_some_and(|q| q.has_filters());
        let exact = params.element_only || query.is_some_and(|q| q.element_id.is_some());
        if params.wait.is_some() {
            tuning = UiAncestorTuning::default();
        }
        if params.wait.is_some()
            || params.scope != UiInspectScope::Content
            || !(filtered || exact || params.focused_only)
        {
            tuning.max_context_ancestors = 0;
        }
        if !(filtered || exact || params.focused_only || params.scope == UiInspectScope::Menus) {
            tuning.max_ancestor_labels = 0;
        }
        if tuning.max_ancestor_labels == 0 && tuning.max_context_ancestors == 0 {
            tuning.max_ancestor_depth = 0;
        }
        Self {
            tuning,
            attach_focus: !exact && !params.focused_only && params.wait.is_none(),
        }
    }
}

// Each edge consumes a step, including unnamed and protected wrappers.
// Sharing the tail avoids copying paths across wide sibling lists.
#[derive(Clone)]
pub(super) struct Path<T>(Option<Rc<Frame<T>>>);

struct Frame<T> {
    parent: Path<T>,
    identity: T,
    fingerprint: OnceCell<Option<String>>,
    role: String,
    name: Option<String>,
    kind: Option<AncestorKind>,
}

impl<T> Default for Path<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: Clone> Path<T> {
    pub(super) fn extend(
        &self,
        identity: T,
        role: &str,
        name: Option<&str>,
        kind: Option<AncestorKind>,
    ) -> Self {
        let name = name
            .filter(|s| !s.trim().is_empty())
            .map(|s| s[..s.floor_char_boundary(64.min(s.len()))].to_owned());
        let kind = kind.filter(|k| *k != AncestorKind::Group || name.is_some());
        Self(Some(Rc::new(Frame {
            parent: self.clone(),
            identity,
            fingerprint: OnceCell::new(),
            role: role.to_owned(),
            name,
            kind,
        })))
    }

    pub(super) fn project(
        &self,
        tuning: UiAncestorTuning,
        mut identify: impl FnMut(&T) -> Option<String>,
    ) -> (Vec<String>, Vec<Ancestor>) {
        let mut labels = Vec::new();
        let mut ancestors = Vec::new();
        let mut next = self.0.as_ref();
        for _ in 0..tuning.max_ancestor_depth {
            let Some(frame) = next else { break };
            if labels.len() < tuning.max_ancestor_labels as usize
                && let Some(label) = &frame.name
            {
                labels.push(label.clone());
            }
            if tuning.max_context_ancestors > 0
                && let Some(kind) = frame.kind
                && let Some(fingerprint) =
                    frame.fingerprint.get_or_init(|| identify(&frame.identity))
            {
                ancestors.push(Ancestor {
                    fingerprint: fingerprint.clone(),
                    role: frame.role.clone(),
                    name: frame.name.clone(),
                    kind,
                });
            }
            next = frame.parent.0.as_ref();
        }
        labels.reverse();
        ancestors.reverse();
        (labels, ancestors)
    }
}

// The broker accounts for optional labels against the final wire budget.
pub(super) fn estimated_node_bytes(node: &mut CollectedUiNode, fallback: usize) -> usize {
    let labels = std::mem::take(&mut node.ancestor_path);
    let bytes = serde_json::to_vec(node).map_or(fallback, |encoded| encoded.len());
    node.ancestor_path = labels;
    bytes
}

#[cfg(any(windows, target_os = "linux"))]
#[derive(Default)]
pub(super) struct FocusCandidate {
    node: Option<Box<CollectedUiNode>>,
    conflicting: bool,
}

#[cfg(any(windows, target_os = "linux"))]
impl FocusCandidate {
    pub(super) fn observe(&mut self, mut node: CollectedUiNode) {
        if self
            .node
            .as_ref()
            .is_some_and(|old| old.fingerprint != node.fingerprint)
        {
            self.conflicting = true;
        }
        node.parent_index = None;
        self.node = Some(Box::new(node));
    }

    pub(super) fn finish(self) -> Option<Box<CollectedUiNode>> {
        if self.conflicting { None } else { self.node }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> UiInspectParams {
        use desk_agent_protocol::computer_use::UiInspectQuery;
        UiInspectParams {
            retirement_candidates: vec![],
            wait: None,
            allow_unfiltered: false,
            overview: false,
            query: Some(UiInspectQuery {
                query: Some("Title".to_string()),
                ..Default::default()
            }),
            element_only: false,
            scope: UiInspectScope::Content,
            focused_only: false,
            root: None,
            max_depth: 1,
            max_nodes: 64,
            max_bytes: 32768,
        }
    }

    #[test]
    fn parent_search_depth_is_independent_and_exact_reads_exclude_unrelated_focus() {
        let mut params = request();
        let mut tuning = UiAncestorTuning::default();
        let path = PathPolicy::for_read(&params, tuning);
        assert_eq!(path.tuning.max_ancestor_depth, 16);
        assert!(path.attach_focus);
        params.max_depth = 16;
        tuning.max_ancestor_depth = 1;
        params.query = None;
        params.element_only = true;
        let exact = PathPolicy::for_read(&params, tuning);
        assert_eq!(exact.tuning.max_ancestor_depth, 1);
        assert_eq!(exact.tuning.max_context_ancestors, 2);
        assert!(!exact.attach_focus);
        params.element_only = false;
        params.focused_only = true;
        let focus = PathPolicy::for_read(&params, tuning);
        assert_eq!(focus.tuning, tuning);
        assert!(!focus.attach_focus);
        tuning.max_ancestor_labels = 0;
        tuning.max_context_ancestors = 0;
        assert_eq!(
            PathPolicy::for_read(&params, tuning)
                .tuning
                .max_ancestor_depth,
            0
        );
    }

    #[test]
    fn wait_and_menus_do_not_enable_extra_container_or_focus_reads() {
        let mut params = request();
        params.scope = UiInspectScope::Menus;
        let menus = PathPolicy::for_read(&params, UiAncestorTuning::default());
        assert_eq!(menus.tuning.max_context_ancestors, 0);
        params.scope = UiInspectScope::Content;
        params.wait = Some(desk_agent_protocol::computer_use::UiWait {
            condition: desk_agent_protocol::computer_use::UiWaitCondition::Appeared,
            timeout_ms: 500,
            desired: None,
        });
        let wait = PathPolicy::for_read(&params, UiAncestorTuning::default());
        assert_eq!(wait.tuning.max_context_ancestors, 0);
        assert!(!wait.attach_focus);
    }

    #[test]
    fn projected_labels_keep_nearest_named_nodes_in_order_and_skip_anonymous_groups() {
        let path = Path::default()
            .extend("outer", "Group", Some("outer"), Some(AncestorKind::Group))
            .extend("named", "Group", Some("section"), Some(AncestorKind::Group))
            .extend("layout", "Group", None, Some(AncestorKind::Group))
            .extend(
                "list",
                "List",
                Some("items"),
                Some(AncestorKind::Collection),
            );
        let mut tuning = UiAncestorTuning {
            max_ancestor_labels: 2,
            ..Default::default()
        };
        let (labels, containers) = path.project(tuning, |id| Some(id.to_string()));
        assert_eq!(labels, ["section", "items"]);
        assert_eq!(containers.len(), 3);
        assert_eq!(containers[1].fingerprint, "named");
        tuning.max_ancestor_depth = 0;
        let (labels, containers) = path.project(tuning, |_| panic!());
        assert!(labels.is_empty() && containers.is_empty());
    }

    #[test]
    fn ancestor_depth_counts_wrappers_independently_of_label_limit() {
        let path = Path::default()
            .extend("popover", "Popover", None, Some(AncestorKind::Boundary))
            .extend(
                "items",
                "List",
                Some("Items"),
                Some(AncestorKind::Collection),
            )
            .extend("inner", "Wrapper", None, None);
        let mut tuning = UiAncestorTuning {
            max_ancestor_depth: 1,
            max_context_ancestors: 2,
            max_ancestor_labels: 1,
        };
        let identify = |s: &&str| Some(s.to_string());
        let (labels, containers) = path.project(tuning, identify);
        assert!(labels.is_empty() && containers.is_empty());
        tuning.max_ancestor_depth = 3;
        let (labels, containers) = path.project(tuning, identify);
        assert_eq!(labels, ["Items"]);
        assert_eq!(containers[0].fingerprint, "popover");
        assert_eq!(containers[1].fingerprint, "items");
        tuning.max_ancestor_labels = 0;
        let (labels, containers) =
            path.project(tuning, |_| panic!("shared parent already resolved"));
        assert!(labels.is_empty());
        assert_eq!(containers.len(), 2);
        tuning.max_context_ancestors = 0;
        tuning.max_ancestor_labels = 8;
        let (labels, containers) = path.project(tuning, |_| panic!());
        assert_eq!(labels, ["Items"]);
        assert!(containers.is_empty());
    }
}
