//! The run workspace's layout: a split tree of groups, each group a set of tabbed panes.
//!
//! ```text
//!   split, side by side (ratio .56)
//!  +---------------------------+----------------------+
//!  | [Graph]                   | [Log] Data Files ... |
//!  |                           |                      |
//!  +---------------------------+                      |
//!  | [Tasks] Pack  Launch      |                      |
//!  |                           |                      |
//!  +---------------------------+----------------------+
//!   split, stacked (ratio by graph depth)
//! ```
//!
//! Every leaf of [`DockLayout`] is a [`GroupId`]; the groups hold the tabs. Every pane appears
//! at most once; a pane that appears nowhere is closed and can be reopened.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use rune_kit::{
    DockAxis, DockBranch, DockDropTarget, DockEdge, DockLayout, DockNode, DockZoneConfig,
};
use serde::{Deserialize, Serialize};

/// The smallest share either side of a split may be resized to.
pub const MIN_SHARE: f32 = 0.12;

/// Points along the workspace's border where a dropped pane takes a full side of it.
pub const OUTER_BAND: f32 = 28.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneKind {
    Tasks,
    Timeline,
    Graph,
    Data,
    Files,
    Transcript,
    Compare,
    Pack,
    Launch,
    Log,
    Agent,
    History,
    Report,
    Terminal,
}

impl PaneKind {
    pub const ALL: [PaneKind; 14] = [
        PaneKind::Tasks,
        PaneKind::Timeline,
        PaneKind::Graph,
        PaneKind::Data,
        PaneKind::Files,
        PaneKind::Transcript,
        PaneKind::Compare,
        PaneKind::Pack,
        PaneKind::Launch,
        PaneKind::Log,
        PaneKind::Agent,
        PaneKind::History,
        PaneKind::Report,
        PaneKind::Terminal,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PaneKind::Tasks => "Tasks",
            PaneKind::Timeline => "Timeline",
            PaneKind::Graph => "Graph",
            PaneKind::Data => "Data",
            PaneKind::Files => "Files",
            PaneKind::Transcript => "Transcript",
            PaneKind::Compare => "Compare",
            PaneKind::Pack => "Pack",
            PaneKind::Launch => "Launch",
            PaneKind::Log => "Log",
            PaneKind::Agent => "Agent",
            PaneKind::History => "History",
            PaneKind::Report => "Report",
            PaneKind::Terminal => "Terminal",
        }
    }
}

/// How wide each pane's list is beside its content, once dragged; `None` is the pane's own width.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rails {
    #[serde(skip_serializing_if = "Option::is_none")]
    history: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pack: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<f32>,
}

impl Rails {
    pub const MIN: f32 = 140.0;

    fn slot(&mut self, kind: PaneKind) -> Option<&mut Option<f32>> {
        match kind {
            PaneKind::History => Some(&mut self.history),
            PaneKind::Pack => Some(&mut self.pack),
            PaneKind::Files => Some(&mut self.files),
            _ => None,
        }
    }

    pub fn width(mut self, kind: PaneKind) -> f32 {
        let fitted = match kind {
            PaneKind::History => 236.0,
            PaneKind::Files => 210.0,
            _ => 190.0,
        };
        self.slot(kind).and_then(|slot| *slot).unwrap_or(fitted)
    }

    pub fn set(&mut self, kind: PaneKind, width: Option<f32>) {
        if let Some(slot) = self.slot(kind) {
            *slot = width.map(|width| width.max(Rails::MIN));
        }
    }

    pub fn is_fitted(&self) -> bool {
        *self == Rails::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RailDrag {
    pub kind: PaneKind,
    pub from: f32,
    pub now: f32,
}

/// A group's identity: a leaf of the layout's split tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GroupId(u32);

impl GroupId {
    pub fn key(self) -> String {
        format!("ws-g-{}", self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub id: GroupId,
    pub tabs: Vec<PaneKind>,
    pub active: PaneKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub layout: DockLayout<GroupId>,
    groups: Vec<Group>,
}

/// The columns of stacked groups the layout was saved as before it was a split tree.
#[derive(Deserialize)]
pub struct Columns {
    columns: Vec<Column>,
}

#[derive(Deserialize)]
struct Column {
    groups: Vec<StackedGroup>,
    share: f32,
}

#[derive(Deserialize)]
struct StackedGroup {
    tabs: Vec<PaneKind>,
    active: PaneKind,
    share: f32,
}

impl From<Columns> for Workspace {
    fn from(Columns { columns }: Columns) -> Workspace {
        let mut groups = Vec::new();
        let mut row = Vec::new();
        for column in columns {
            let mut stack = Vec::new();
            for stacked in column.groups {
                let id = GroupId(groups.len() as u32);
                groups.push(Group {
                    id,
                    tabs: stacked.tabs,
                    active: stacked.active,
                });
                stack.push((DockNode::Leaf(id), stacked.share));
            }
            if let Some(node) = chain(stack, DockAxis::Vertical) {
                row.push((node, column.share));
            }
        }
        Workspace {
            layout: DockLayout::from_root(chain(row, DockAxis::Horizontal)),
            groups,
        }
    }
}

fn chain(nodes: Vec<(DockNode<GroupId>, f32)>, axis: DockAxis) -> Option<DockNode<GroupId>> {
    let share = |share: f32| {
        if share.is_finite() && share > 0.0 {
            share
        } else {
            MIN_SHARE
        }
    };
    let mut nodes = nodes.into_iter().rev();
    let (mut tail, last) = nodes.next()?;
    let mut rest = share(last);
    for (node, first) in nodes {
        let first = share(first);
        tail = DockNode::Split {
            axis,
            ratio: first / (first + rest),
            first: Box::new(node),
            second: Box::new(tail),
        };
        rest += first;
    }
    Some(tail)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

pub fn zones() -> DockZoneConfig {
    DockZoneConfig::new().outer_edge_band(OUTER_BAND)
}

impl Workspace {
    /// The layout for a run whose task graph is `depth` layers deep: the graph stacked over the
    /// tasks, taller the deeper the graph, beside the log.
    pub fn for_depth(depth: usize) -> Workspace {
        use PaneKind::{
            Compare, Data, Files, Graph, History, Launch, Log, Pack, Tasks, Timeline, Transcript,
        };
        let graph = (0.12 + 0.07 * depth as f32).clamp(0.22, 0.55);
        let leaf = |id| Box::new(DockNode::Leaf(GroupId(id)));
        let root = DockNode::Split {
            axis: DockAxis::Horizontal,
            ratio: 0.56,
            first: Box::new(DockNode::Split {
                axis: DockAxis::Vertical,
                ratio: graph,
                first: leaf(0),
                second: leaf(1),
            }),
            second: leaf(2),
        };
        Workspace {
            layout: DockLayout::from_root(Some(root)),
            groups: vec![
                group(0, &[Graph, Timeline]),
                group(1, &[Tasks, Compare, Pack, History, Launch]),
                group(2, &[Log, Data, Files, Transcript]),
            ],
        }
    }

    pub fn group(&self, id: GroupId) -> Option<&Group> {
        self.groups.iter().find(|group| group.id == id)
    }

    pub fn groups(&self) -> impl Iterator<Item = &Group> + '_ {
        self.layout
            .panes()
            .into_iter()
            .filter_map(|id| self.group(*id))
    }

    pub fn locate(&self, kind: PaneKind) -> Option<GroupId> {
        self.groups
            .iter()
            .find(|group| group.tabs.contains(&kind))
            .map(|group| group.id)
    }

    /// Whether `kind` is the front tab of its group.
    pub fn showing(&self, kind: PaneKind) -> bool {
        self.groups
            .iter()
            .any(|group| group.active == kind && group.tabs.contains(&kind))
    }

    pub fn closed(&self) -> impl Iterator<Item = PaneKind> + '_ {
        PaneKind::ALL
            .into_iter()
            .filter(|kind| self.locate(*kind).is_none())
    }

    /// Shows `kind`: brings it to the front of its group, or reopens it when it was closed,
    /// beside a pane it shares a group with by default, else in the first group. The agent
    /// reopens in a group of its own under the pack, and the report beside the files.
    pub fn activate(&mut self, kind: PaneKind) {
        self.place(kind);
        self.unhide(kind);
    }

    fn place(&mut self, kind: PaneKind) {
        if let Some(group) = self.groups.iter_mut().find(|g| g.tabs.contains(&kind)) {
            group.active = kind;
            return;
        }
        if kind == PaneKind::Agent
            && let Some(pack) = self.locate(PaneKind::Pack)
        {
            return self.split(kind, pack, DockEdge::Bottom);
        }
        if kind == PaneKind::Report
            && let Some(files) = self.locate(PaneKind::Files)
        {
            return self.join(kind, files);
        }
        if kind == PaneKind::Terminal
            && let Some(log) = self.locate(PaneKind::Log)
        {
            return self.join(kind, log);
        }
        let default = Workspace::for_depth(0);
        let home = default
            .locate(kind)
            .and_then(|id| default.group(id))
            .into_iter()
            .flat_map(|group| group.tabs.iter())
            .find_map(|other| self.locate(*other))
            .or_else(|| self.layout.panes().first().map(|id| **id));
        match home {
            Some(home) => self.join(kind, home),
            None => {
                *self = default;
                self.place(kind);
            }
        }
    }

    pub fn maximized(&self) -> Option<GroupId> {
        self.layout.maximized().copied()
    }

    pub fn visible(&self, id: GroupId) -> bool {
        self.maximized().is_none_or(|max| max == id)
    }

    /// Fills the workspace with `kind`'s group, or puts every group back when it already does.
    pub fn toggle_maximized(&mut self, kind: PaneKind) {
        if let Some(id) = self.locate(kind) {
            self.layout.toggle_maximize(id);
        }
    }

    fn unhide(&mut self, kind: PaneKind) {
        if self.locate(kind).is_none_or(|id| !self.visible(id)) {
            self.layout.restore();
        }
    }

    /// Closes `kind`, unless it is the last open pane.
    pub fn close(&mut self, kind: PaneKind) {
        if self.closed().count() + 1 >= PaneKind::ALL.len() {
            return;
        }
        self.remove(kind);
    }

    /// Moves `kind` to a dropped-on `target`: among a group's tabs, onto one of its edges, or
    /// onto an edge of the whole workspace. Dropping a pane on its own group, or splitting a
    /// group that holds only that pane, leaves the layout as it was.
    pub fn dock(&mut self, kind: PaneKind, target: &DockDropTarget<GroupId>) {
        let Some(from) = self.locate(kind) else {
            return;
        };
        let alone = self.group(from).is_some_and(|group| group.tabs.len() == 1);
        match *target {
            DockDropTarget::Leaf {
                pane,
                edge: DockEdge::Center,
            } if pane == from => self.activate(kind),
            DockDropTarget::Leaf {
                pane,
                edge: DockEdge::Center,
            } => {
                if self.group(pane).is_some() {
                    self.remove(kind);
                    self.join(kind, pane);
                }
            }
            DockDropTarget::Leaf { pane, edge } => {
                if self.group(pane).is_none() || (pane == from && alone) {
                    return;
                }
                self.remove(kind);
                self.split(kind, pane, edge);
            }
            DockDropTarget::Outer(edge) => {
                if edge.is_center() || (alone && self.layout.pane_count() == 1) {
                    return;
                }
                self.remove(kind);
                let id = self.add(kind);
                self.layout
                    .dock_at_root(id, edge, zones().outer_edge_fraction);
            }
            DockDropTarget::Empty => {}
        }
        self.unhide(kind);
    }

    pub fn resize(&mut self, path: &[DockBranch], ratio: f32) {
        self.layout
            .set_ratio_in(path, ratio, MIN_SHARE, 1.0 - MIN_SHARE);
    }

    pub fn even(&mut self, path: &[DockBranch]) {
        self.layout.reset_ratio(path);
    }

    /// Repairs a layout read from disk: drops repeated and empty entries, groups the tree does
    /// not hold and leaves no group backs, and fixes each group's active pane. A layout with no
    /// panes left is `None`.
    pub fn repaired(mut self) -> Option<Workspace> {
        self.layout.sanitize();
        let mut seen = HashSet::new();
        let mut groups = Vec::new();
        for id in self.layout.panes() {
            let Some(mut group) = self.group(*id).cloned() else {
                continue;
            };
            group.tabs.retain(|tab| seen.insert(*tab));
            if !group.tabs.contains(&group.active)
                && let Some(first) = group.tabs.first()
            {
                group.active = *first;
            }
            if !group.tabs.is_empty() {
                groups.push(group);
            }
        }
        let kept: HashSet<GroupId> = groups.iter().map(|group| group.id).collect();
        self.layout.retain(|id| kept.contains(id));
        self.groups = groups;
        (!self.layout.is_empty()).then_some(self)
    }

    fn add(&mut self, kind: PaneKind) -> GroupId {
        let id = GroupId(
            self.groups
                .iter()
                .map(|group| group.id.0 + 1)
                .max()
                .unwrap_or(0),
        );
        self.groups.push(Group {
            id,
            tabs: vec![kind],
            active: kind,
        });
        id
    }

    fn join(&mut self, kind: PaneKind, id: GroupId) {
        if let Some(group) = self.groups.iter_mut().find(|group| group.id == id) {
            group.tabs.push(kind);
            group.active = kind;
        }
    }

    fn split(&mut self, kind: PaneKind, anchor: GroupId, edge: DockEdge) {
        let id = self.add(kind);
        let placed = self
            .layout
            .dock_at_leaf(id, &anchor, edge, zones().leaf_split_ratio);
        if !placed.changed() {
            self.groups.retain(|group| group.id != id);
        }
    }

    fn remove(&mut self, kind: PaneKind) {
        let Some(group) = self.groups.iter_mut().find(|g| g.tabs.contains(&kind)) else {
            return;
        };
        group.tabs.retain(|tab| *tab != kind);
        if group.active == kind
            && let Some(first) = group.tabs.first()
        {
            group.active = *first;
        }
        if group.tabs.is_empty() {
            let id = group.id;
            self.groups.retain(|group| group.id != id);
            self.layout.remove(&id);
        }
    }
}

/// How deep `tasks` (name, dependencies) make the graph: the longest dependency chain, in
/// layers. A dependency on a task already on the chain (a cycle) adds nothing.
pub fn depth<'a>(tasks: impl IntoIterator<Item = (&'a str, &'a [String])>) -> usize {
    use std::collections::{HashMap, HashSet};

    fn layer<'a>(
        name: &'a str,
        deps: &HashMap<&'a str, &'a [String]>,
        memo: &mut HashMap<&'a str, usize>,
        chain: &mut HashSet<&'a str>,
    ) -> usize {
        if let Some(n) = memo.get(name) {
            return *n;
        }
        if !chain.insert(name) {
            return 0;
        }
        let below = deps
            .get(name)
            .into_iter()
            .flat_map(|ds| ds.iter())
            .filter_map(|d| deps.get_key_value(d.as_str()).map(|(k, _)| *k))
            .map(|d| layer(d, deps, memo, chain))
            .max()
            .unwrap_or(0);
        chain.remove(name);
        memo.insert(name, below + 1);
        below + 1
    }

    let deps: HashMap<&str, &[String]> = tasks.into_iter().collect();
    let mut memo = HashMap::new();
    let mut chain = HashSet::new();
    deps.keys()
        .map(|name| layer(name, &deps, &mut memo, &mut chain))
        .max()
        .unwrap_or(0)
}

/// The group on `edge`'s side of `from` in the laid-out `rects` (`[x, y, w, h]`): of those wholly
/// past that side, the ones that line up with it across first, then the nearest.
pub fn neighbour<K: Copy + Eq + Hash>(
    rects: &HashMap<K, [f32; 4]>,
    from: K,
    edge: Edge,
) -> Option<K> {
    let [fx, fy, fw, fh] = *rects.get(&from)?;
    let overlap = |a0: f32, a1: f32, b0: f32, b1: f32| (a1.min(b1) - a0.max(b0)).max(0.0);
    rects
        .iter()
        .filter(|(at, _)| **at != from)
        .filter_map(|(at, &[x, y, w, h])| {
            let (gap, across, offset) = match edge {
                Edge::Left => (fx - (x + w), overlap(y, y + h, fy, fy + fh), (y - fy).abs()),
                Edge::Right => (
                    x - (fx + fw),
                    overlap(y, y + h, fy, fy + fh),
                    (y - fy).abs(),
                ),
                Edge::Top => (fy - (y + h), overlap(x, x + w, fx, fx + fw), (x - fx).abs()),
                Edge::Bottom => (
                    y - (fy + fh),
                    overlap(x, x + w, fx, fx + fw),
                    (x - fx).abs(),
                ),
            };
            (gap > -1.0).then_some((*at, across <= 0.0, gap + offset))
        })
        .min_by(|a, b| {
            (a.1, a.2)
                .partial_cmp(&(b.1, b.2))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(at, _, _)| at)
}

fn group(id: u32, tabs: &[PaneKind]) -> Group {
    Group {
        id: GroupId(id),
        tabs: tabs.to_vec(),
        active: tabs[0],
    }
}

#[cfg(test)]
mod tests {
    use rune_kit::{DockAxis, DockBranch, DockDropTarget, DockEdge, DockNode};

    use crate::workspace::{
        Columns, Edge, GroupId, MIN_SHARE, PaneKind, Rails, Workspace, depth, neighbour,
    };

    use DockBranch::{First, Second};
    use PaneKind::{
        Agent, Compare, Data, Files, Graph, History, Launch, Log, Pack, Report, Tasks, Timeline,
        Transcript,
    };

    fn node(n: &DockNode<GroupId>, w: &Workspace) -> String {
        match n {
            DockNode::Leaf(id) => {
                let group = w.group(*id).unwrap();
                let tabs: Vec<_> = group.tabs.iter().map(|t| t.label()).collect();
                format!("[{}]", tabs.join(" "))
            }
            DockNode::Split {
                axis,
                first,
                second,
                ..
            } => {
                let sep = if *axis == DockAxis::Horizontal {
                    "|"
                } else {
                    "/"
                };
                format!("({} {sep} {})", node(first, w), node(second, w))
            }
        }
    }

    fn tree(w: &Workspace) -> String {
        w.layout.root().map_or(String::new(), |root| node(root, w))
    }

    fn tabs(w: &Workspace) -> Vec<Vec<PaneKind>> {
        w.groups().map(|g| g.tabs.clone()).collect()
    }

    fn at(w: &Workspace, kind: PaneKind) -> GroupId {
        w.locate(kind).unwrap()
    }

    fn into(w: &Workspace, kind: PaneKind) -> DockDropTarget<GroupId> {
        DockDropTarget::Leaf {
            pane: at(w, kind),
            edge: DockEdge::Center,
        }
    }

    fn onto(w: &Workspace, kind: PaneKind, edge: DockEdge) -> DockDropTarget<GroupId> {
        DockDropTarget::Leaf {
            pane: at(w, kind),
            edge,
        }
    }

    fn columns(text: &str) -> Workspace {
        Workspace::from(toml::from_str::<Columns>(text).unwrap())
    }

    fn ratio(w: &Workspace, path: &[DockBranch]) -> f32 {
        w.layout.split_ratio(path).unwrap()
    }

    fn every_group_is_a_leaf(w: &Workspace) {
        let leaves: Vec<GroupId> = w.layout.panes().into_iter().copied().collect();
        let mut groups: Vec<GroupId> = w.groups.iter().map(|g| g.id).collect();
        let mut sorted = leaves.clone();
        sorted.sort_by_key(|id| id.0);
        groups.sort_by_key(|id| id.0);
        assert_eq!(sorted, groups, "groups and leaves match one to one");
        for group in &w.groups {
            assert!(!group.tabs.is_empty());
            assert!(group.tabs.contains(&group.active));
        }
    }

    #[test]
    fn a_neighbour_is_the_nearest_group_on_that_side_lined_up_first() {
        //   +------+-----+
        //   | 0,0  |     |
        //   +------+ 1,0 |
        //   | 0,1  |     |
        //   +--+---+-----+
        //   |0,2|
        //   +---+
        let rects = std::collections::HashMap::from([
            ((0, 0), [0.0, 0.0, 600.0, 300.0]),
            ((0, 1), [0.0, 304.0, 600.0, 300.0]),
            ((0, 2), [0.0, 608.0, 200.0, 100.0]),
            ((1, 0), [604.0, 0.0, 400.0, 604.0]),
        ]);
        let go = |from, edge| neighbour(&rects, from, edge);
        assert_eq!(go((0, 0), Edge::Bottom), Some((0, 1)));
        assert_eq!(go((0, 1), Edge::Bottom), Some((0, 2)));
        assert_eq!(go((0, 1), Edge::Top), Some((0, 0)));
        assert_eq!(go((0, 0), Edge::Right), Some((1, 0)));
        assert_eq!(go((0, 1), Edge::Right), Some((1, 0)));
        assert_eq!(go((1, 0), Edge::Left), Some((0, 0)));
        assert_eq!(go((0, 0), Edge::Left), None);
        assert_eq!(go((0, 0), Edge::Top), None);
        assert_eq!(
            go((1, 0), Edge::Bottom),
            Some((0, 2)),
            "nothing lines up, so the nearest"
        );
        assert_eq!(go((9, 9), Edge::Left), None);
    }

    #[test]
    fn the_default_stacks_the_graph_over_the_tasks_beside_the_log() {
        let w = Workspace::for_depth(3);
        assert_eq!(
            tree(&w),
            "(([Graph Timeline] / [Tasks Compare Pack History Launch]) | [Log Data Files Transcript])"
        );
        assert!((ratio(&w, &[]) - 0.56).abs() < 1e-6);
        every_group_is_a_leaf(&w);
        assert_eq!(
            w.closed().collect::<Vec<_>>(),
            vec![Agent, Report, PaneKind::Terminal]
        );
        assert!(w.showing(Graph) && w.showing(Tasks) && w.showing(Log));
        assert!(!w.showing(Timeline));
    }

    #[test]
    fn a_dragged_list_keeps_its_width_and_a_reset_goes_back_to_the_fitted_one() {
        let mut rails = Rails::default();
        assert!(rails.is_fitted());
        let fitted = rails.width(History);
        assert!(fitted > rails.width(Pack), "the saves list is the widest");

        rails.set(History, Some(320.0));
        assert_eq!(rails.width(History), 320.0);
        assert_eq!(rails.width(Pack), Rails::default().width(Pack));
        assert!(!rails.is_fitted());

        rails.set(Files, Some(12.0));
        assert_eq!(rails.width(Files), Rails::MIN, "no narrower than the least");

        rails.set(Tasks, Some(400.0));
        assert_eq!(
            rails.width(Tasks),
            Rails::default().width(Tasks),
            "a pane without a list keeps none"
        );

        let stored = toml::to_string(&rails).unwrap();
        assert_eq!(stored, "history = 320.0\nfiles = 140.0\n");
        assert_eq!(toml::from_str::<Rails>(&stored).unwrap(), rails);

        rails.set(History, None);
        rails.set(Files, None);
        assert_eq!(rails.width(History), fitted);
        assert!(rails.is_fitted());
    }

    #[test]
    fn a_deeper_graph_gets_a_taller_pane_within_bounds() {
        let share = |d| ratio(&Workspace::for_depth(d), &[First]);
        assert!(share(1) < share(4));
        assert!(share(4) < share(6));
        assert!((share(0) - 0.22).abs() < 1e-6);
        assert!((share(40) - 0.55).abs() < 1e-6);
    }

    #[test]
    fn depth_counts_the_longest_chain_and_survives_cycles() {
        let t =
            |n: &'static str, d: &[&str]| (n, d.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let graph = [
            t("draft", &[]),
            t("shape", &["draft"]),
            t("polish", &["shape"]),
            t("audit", &["polish"]),
            t("side", &["draft"]),
            t("ghost", &["missing"]),
        ];
        let view = graph.iter().map(|(n, d)| (*n, d.as_slice()));
        assert_eq!(depth(view), 4);
        let cyclic = [t("a", &["b"]), t("b", &["a"])];
        assert_eq!(depth(cyclic.iter().map(|(n, d)| (*n, d.as_slice()))), 2);
        assert_eq!(depth(std::iter::empty::<(&str, &[String])>()), 0);
    }

    #[test]
    fn docking_into_a_group_adds_a_tab_and_shows_it() {
        let mut w = Workspace::for_depth(2);
        let target = into(&w, Tasks);
        w.dock(Log, &target);
        assert_eq!(
            tree(&w),
            "(([Graph Timeline] / [Tasks Compare Pack History Launch Log]) | [Data Files Transcript])"
        );
        assert!(w.showing(Log) && w.showing(Data));
        every_group_is_a_leaf(&w);
    }

    #[test]
    fn splitting_an_edge_makes_a_new_group_from_half_the_target() {
        let mut w = Workspace::for_depth(2);
        let target = onto(&w, Tasks, DockEdge::Bottom);
        w.dock(Pack, &target);
        assert_eq!(
            tree(&w),
            "(([Graph Timeline] / ([Tasks Compare History Launch] / [Pack])) | [Log Data Files Transcript])"
        );
        assert!((ratio(&w, &[First, Second]) - 0.5).abs() < 1e-6);
        assert!(w.showing(Pack));

        let target = onto(&w, Log, DockEdge::Right);
        w.dock(Graph, &target);
        assert_eq!(
            tree(&w),
            "(([Timeline] / ([Tasks Compare History Launch] / [Pack])) | ([Log Data Files Transcript] | [Graph]))"
        );

        let target = onto(&w, Tasks, DockEdge::Left);
        w.dock(Launch, &target);
        assert_eq!(
            tree(&w),
            "(([Timeline] / (([Launch] | [Tasks Compare History]) / [Pack])) | ([Log Data Files Transcript] | [Graph]))"
        );
        every_group_is_a_leaf(&w);
    }

    #[test]
    fn splitting_a_pane_off_its_own_group_works_but_a_lone_pane_stays_put() {
        let mut w = Workspace::for_depth(2);
        let target = onto(&w, Pack, DockEdge::Top);
        w.dock(Pack, &target);
        assert_eq!(
            tree(&w),
            "(([Graph Timeline] / ([Pack] / [Tasks Compare History Launch])) | [Log Data Files Transcript])"
        );
        let before = w.clone();
        let target = onto(&w, Pack, DockEdge::Left);
        w.dock(Pack, &target);
        assert_eq!(w, before);
        w.activate(Timeline);
        let target = into(&w, Timeline);
        w.dock(Graph, &target);
        assert_eq!(tree(&w), tree(&before));
        assert!(w.showing(Graph));
        every_group_is_a_leaf(&w);
    }

    #[test]
    fn a_pane_dropped_on_the_workspace_border_takes_a_quarter_of_that_side() {
        let mut w = Workspace::for_depth(2);
        w.dock(Data, &DockDropTarget::Outer(DockEdge::Bottom));
        assert_eq!(
            tree(&w),
            "((([Graph Timeline] / [Tasks Compare Pack History Launch]) | [Log Files Transcript]) / [Data])"
        );
        assert!((ratio(&w, &[]) - 0.75).abs() < 1e-6);
        w.dock(Data, &DockDropTarget::Outer(DockEdge::Left));
        assert!(tree(&w).starts_with("([Data] | "));
        assert!((ratio(&w, &[]) - 0.25).abs() < 1e-6);
        every_group_is_a_leaf(&w);

        let before = w.clone();
        w.dock(Data, &DockDropTarget::Outer(DockEdge::Center));
        w.dock(Data, &DockDropTarget::Empty);
        assert_eq!(w, before);

        for kind in PaneKind::ALL {
            if kind != Data {
                w.close(kind);
            }
        }
        let alone = w.clone();
        w.dock(Data, &DockDropTarget::Outer(DockEdge::Right));
        assert_eq!(w, alone, "the only pane has no border to move to");
    }

    #[test]
    fn a_drop_on_a_group_that_is_gone_changes_nothing() {
        let mut w = Workspace::for_depth(2);
        let before = w.clone();
        let gone = GroupId(99);
        w.dock(
            Log,
            &DockDropTarget::Leaf {
                pane: gone,
                edge: DockEdge::Center,
            },
        );
        w.dock(
            Log,
            &DockDropTarget::Leaf {
                pane: gone,
                edge: DockEdge::Left,
            },
        );
        w.dock(Agent, &into(&before, Log));
        assert_eq!(w, before);
    }

    #[test]
    fn closing_folds_space_back_and_never_closes_the_last_pane() {
        let mut w = Workspace::for_depth(2);
        for kind in [Log, Data, Files, Transcript] {
            w.close(kind);
        }
        assert_eq!(
            tree(&w),
            "([Graph Timeline] / [Tasks Compare Pack History Launch])"
        );
        for kind in [Timeline, Graph, Pack, Launch, Compare, History, Tasks] {
            w.close(kind);
        }
        assert_eq!(tree(&w), "[Tasks]");
        assert_eq!(w.closed().count(), 13);
        w.activate(Log);
        assert_eq!(tree(&w), "[Tasks Log]");
        assert!(w.showing(Log));
        every_group_is_a_leaf(&w);
    }

    #[test]
    fn the_report_opens_beside_the_files_or_in_the_first_group() {
        let mut w = Workspace::for_depth(2);
        w.activate(Report);
        assert_eq!(tabs(&w)[2], vec![Log, Data, Files, Transcript, Report]);
        assert!(w.showing(Report));
        w.close(Report);
        w.close(Files);
        w.activate(Report);
        assert_eq!(tabs(&w)[0], vec![Graph, Timeline, Report]);
        assert!(w.showing(Report));
        every_group_is_a_leaf(&w);
    }

    #[test]
    fn a_closed_pane_reopens_beside_its_default_neighbours_and_shows() {
        let mut w = Workspace::for_depth(2);
        w.close(Data);
        assert!(!w.showing(Data));
        w.activate(Data);
        assert_eq!(tabs(&w)[2], vec![Log, Files, Transcript, Data]);
        assert!(w.showing(Data) && !w.showing(Log));
        for kind in [Data, Files, Log, Transcript] {
            w.close(kind);
        }
        w.activate(Data);
        assert_eq!(
            tree(&w),
            "([Graph Timeline Data] / [Tasks Compare Pack History Launch])"
        );
        every_group_is_a_leaf(&w);
    }

    #[test]
    fn the_agent_opens_under_the_pack_and_docks_like_any_pane() {
        let mut w = Workspace::for_depth(2);
        w.activate(Agent);
        assert_eq!(
            tree(&w),
            "(([Graph Timeline] / ([Tasks Compare Pack History Launch] / [Agent])) | [Log Data Files Transcript])"
        );
        assert!((ratio(&w, &[First, Second]) - 0.5).abs() < 1e-6);
        assert!(w.showing(Agent));
        let before = w.clone();
        w.activate(Agent);
        assert_eq!(w, before);
        let target = onto(&w, Log, DockEdge::Right);
        w.dock(Agent, &target);
        assert_eq!(
            tree(&w),
            "(([Graph Timeline] / [Tasks Compare Pack History Launch]) | ([Log Data Files Transcript] | [Agent]))"
        );
        w.close(Agent);
        assert_eq!(tree(&w), tree(&Workspace::for_depth(2)));
        every_group_is_a_leaf(&w);

        let mut w = Workspace::for_depth(2);
        w.close(Pack);
        w.activate(Agent);
        assert_eq!(tabs(&w)[0], vec![Graph, Timeline, Agent]);
    }

    #[test]
    fn closing_the_active_tab_shows_its_neighbour() {
        let mut w = Workspace::for_depth(2);
        w.activate(Pack);
        w.close(Pack);
        assert!(w.showing(Tasks));
    }

    #[test]
    fn resizing_keeps_a_floor_and_a_double_press_evens_the_split() {
        let mut w = Workspace::for_depth(2);
        w.resize(&[], 0.7);
        assert!((ratio(&w, &[]) - 0.7).abs() < 1e-6);
        w.resize(&[], 5.0);
        assert!((ratio(&w, &[]) - (1.0 - MIN_SHARE)).abs() < 1e-6);
        w.resize(&[First], -5.0);
        assert!((ratio(&w, &[First]) - MIN_SHARE).abs() < 1e-6);
        w.even(&[First]);
        assert!((ratio(&w, &[First]) - 0.5).abs() < 1e-6);
        let before = w.clone();
        w.resize(&[Second], 0.3);
        w.resize(&[First, First, First], 0.3);
        assert_eq!(w, before);
    }

    #[test]
    fn a_column_layout_from_disk_becomes_a_split_tree() {
        let text = r#"
            [[columns]]
            share = 0.6
            [[columns.groups]]
            tabs = ["graph"]
            active = "graph"
            share = 0.25
            [[columns.groups]]
            tabs = ["tasks", "pack"]
            active = "pack"
            share = 0.75
            [[columns]]
            share = 0.4
            [[columns.groups]]
            tabs = ["log"]
            active = "log"
            share = 1.0
        "#;
        let w = columns(text).repaired().unwrap();
        assert_eq!(tree(&w), "(([Graph] / [Tasks Pack]) | [Log])");
        assert!((ratio(&w, &[]) - 0.6).abs() < 1e-6);
        assert!((ratio(&w, &[First]) - 0.25).abs() < 1e-6);
        assert!(w.showing(Pack));
        every_group_is_a_leaf(&w);

        let three = r#"
            [[columns]]
            share = 1.0
            [[columns.groups]]
            tabs = ["graph"]
            active = "graph"
            share = 1.0
            [[columns]]
            share = 1.0
            [[columns.groups]]
            tabs = ["tasks"]
            active = "tasks"
            share = 1.0
            [[columns]]
            share = 2.0
            [[columns.groups]]
            tabs = ["log"]
            active = "log"
            share = 1.0
        "#;
        let w = columns(three).repaired().unwrap();
        assert_eq!(tree(&w), "([Graph] | ([Tasks] | [Log]))");
        assert!((ratio(&w, &[]) - 0.25).abs() < 1e-6);
        assert!((ratio(&w, &[Second]) - 1.0 / 3.0).abs() < 1e-6);
    }

    #[test]
    fn a_layout_from_disk_is_repaired_or_refused() {
        let text = r#"
            [[columns]]
            share = 3.0
            [[columns.groups]]
            tabs = ["log", "log", "tasks"]
            active = "graph"
            share = 1.0
            [[columns.groups]]
            tabs = []
            active = "pack"
            share = 1.0
            [[columns]]
            share = 0.0
            [[columns.groups]]
            tabs = ["tasks"]
            active = "tasks"
            share = 0.0
        "#;
        let w = columns(text).repaired().unwrap();
        assert_eq!(tree(&w), "[Log Tasks]");
        assert!(w.showing(Log));
        every_group_is_a_leaf(&w);
        assert_eq!(columns("columns = []").repaired(), None);

        let mut stray = Workspace::for_depth(2);
        stray.groups.push(crate::workspace::group(7, &[Agent]));
        stray.groups[0].tabs.push(Log);
        stray.layout.maximize(GroupId(0));
        let text = toml::to_string(&stray).unwrap();
        let w = toml::from_str::<Workspace>(&text)
            .unwrap()
            .repaired()
            .unwrap();
        assert_eq!(
            tree(&w),
            "(([Graph Timeline Log] / [Tasks Compare Pack History Launch]) | [Data Files Transcript])"
        );
        assert_eq!(
            w.maximized(),
            Some(GroupId(0)),
            "a maximized group stays so"
        );
        assert!(w.closed().any(|kind| kind == Agent));
        every_group_is_a_leaf(&w);

        let mut orphan = Workspace::for_depth(2);
        orphan.layout.maximize(GroupId(2));
        orphan.groups.retain(|group| group.id != GroupId(2));
        let w = orphan.repaired().unwrap();
        assert_eq!(
            tree(&w),
            "([Graph Timeline] / [Tasks Compare Pack History Launch])"
        );
        assert_eq!(
            w.maximized(),
            None,
            "a maximized group that is gone is let go"
        );
    }

    #[test]
    fn a_maximized_group_fills_the_workspace_until_another_pane_is_shown() {
        let mut w = Workspace::for_depth(2);
        let tree_before = tree(&w);
        w.toggle_maximized(Timeline);
        let graph = at(&w, Graph);
        assert_eq!(w.maximized(), Some(graph));
        assert!(w.visible(graph) && !w.visible(at(&w, Log)));
        assert_eq!(tree(&w), tree_before, "the split tree is kept underneath");

        w.activate(Graph);
        assert_eq!(
            w.maximized(),
            Some(graph),
            "a pane in the filling group keeps it"
        );
        w.activate(Log);
        assert_eq!(
            w.maximized(),
            None,
            "a pane in a hidden group puts every group back"
        );

        w.toggle_maximized(Log);
        w.toggle_maximized(Data);
        assert_eq!(w.maximized(), None, "toggling twice restores");

        w.toggle_maximized(Log);
        w.activate(Agent);
        assert_eq!(w.maximized(), None, "a reopened pane outside it restores");

        w.toggle_maximized(Graph);
        let target = into(&w, Graph);
        w.dock(Log, &target);
        assert_eq!(
            w.maximized(),
            Some(graph),
            "a pane dropped into it stays in view"
        );
        w.dock(Log, &DockDropTarget::Outer(DockEdge::Right));
        assert_eq!(w.maximized(), None);

        w.toggle_maximized(Log);
        w.close(Log);
        assert_eq!(w.maximized(), None, "closing its last pane lets it go");
        w.toggle_maximized(PaneKind::Terminal);
        assert_eq!(w.maximized(), None, "a closed pane has nothing to fill");
    }

    #[test]
    fn a_layout_round_trips_through_toml() {
        let mut w = Workspace::for_depth(4);
        w.activate(Agent);
        w.dock(Files, &DockDropTarget::Outer(DockEdge::Top));
        w.toggle_maximized(Files);
        let text = toml::to_string(&w).unwrap();
        assert_eq!(toml::from_str::<Workspace>(&text).unwrap(), w);
    }
}
