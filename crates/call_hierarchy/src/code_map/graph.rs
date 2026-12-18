use collections::{HashSet, IndexMap};
use gpui::{SharedString, Task};
use language::Location;

use super::{
    Direction,
    analysis::{Member, Neighbor},
};

pub(super) const CARD_WIDTH: f32 = 216.;
pub(super) const COLUMN: f32 = CARD_WIDTH + 84.;
pub(super) const HEADER: f32 = 36.;
pub(super) const ROW: f32 = 29.;
const GAP: f32 = 22.;

pub(super) type NodeId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Relation {
    Call,
    Read,
    Write,
    ReadWrite,
    Event,
    Reference,
}

impl Relation {
    pub fn matches(self, filter: Option<Self>) -> bool {
        filter.is_none_or(|filter| {
            self == filter
                || (self == Self::ReadWrite && matches!(filter, Self::Read | Self::Write))
        })
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Call => "→",
            Self::Read => "R",
            Self::Write => "W",
            Self::ReadWrite => "RW",
            Self::Event => "⚡",
            Self::Reference => "Ref",
        }
    }
}

#[derive(Default)]
pub(super) struct Branch {
    pub open: bool,
    pub loading: Option<Task<()>>,
    pub loaded: bool,
    pub message: Option<SharedString>,
    pub children: Vec<NodeId>,
}

pub(super) struct Link {
    pub parent_row: usize,
    pub row: usize,
    pub relation: Relation,
    pub sites: Vec<Location>,
}

pub(super) struct Card {
    pub parent: Option<NodeId>,
    pub depth: i32,
    pub top: f32,
    pub members: Vec<Member>,
    pub links: Vec<Link>,
    pub callers: Branch,
    pub dependencies: Branch,
}

impl Card {
    fn new(parent: Option<NodeId>, depth: i32, members: Vec<Member>) -> Self {
        Self {
            parent,
            depth,
            top: 0.,
            members,
            links: Vec::new(),
            callers: Branch::default(),
            dependencies: Branch::default(),
        }
    }

    pub fn title(&self) -> SharedString {
        self.members
            .first()
            .map(|member| member.owner.as_ref().unwrap_or(&member.name).clone())
            .unwrap_or_default()
    }

    pub fn direction(&self) -> Option<Direction> {
        match self.depth.cmp(&0) {
            std::cmp::Ordering::Less => Some(Direction::Incoming),
            std::cmp::Ordering::Greater => Some(Direction::Outgoing),
            std::cmp::Ordering::Equal => None,
        }
    }

    pub fn branch(&self, direction: Direction) -> &Branch {
        match direction {
            Direction::Incoming => &self.callers,
            Direction::Outgoing => &self.dependencies,
        }
    }

    pub fn branch_mut(&mut self, direction: Direction) -> &mut Branch {
        match direction {
            Direction::Incoming => &mut self.callers,
            Direction::Outgoing => &mut self.dependencies,
        }
    }

    pub fn left(&self) -> f32 {
        self.depth as f32 * COLUMN - CARD_WIDTH / 2.
    }

    pub fn height(&self) -> f32 {
        let rows = self
            .members
            .iter()
            .take_while(|member| !member.is_type())
            .count();
        HEADER + rows as f32 * ROW
    }

    pub fn row_center(&self, row: usize) -> f32 {
        if self.members.get(row).is_some_and(Member::is_type) {
            self.top + HEADER / 2.
        } else {
            self.top + HEADER + (row as f32 + 0.5) * ROW
        }
    }

    fn row_order(&self, row: usize) -> usize {
        if self.members.get(row).is_some_and(Member::is_type) {
            0
        } else {
            row + 1
        }
    }

    fn add(&mut self, neighbor: Neighbor) {
        let row = self
            .members
            .iter()
            .position(|member| member.symbol_key() == neighbor.member.symbol_key())
            .unwrap_or_else(|| {
                self.members.push(neighbor.member);
                self.members.len() - 1
            });
        if let Some(link) = self
            .links
            .iter_mut()
            .find(|link| link.row == row && link.parent_row == neighbor.parent_row)
        {
            for site in neighbor.sites {
                if !link.sites.contains(&site) {
                    link.sites.push(site);
                }
            }
            if link.relation != neighbor.relation {
                link.relation = match (link.relation, neighbor.relation) {
                    (Relation::Reference, kind) => kind,
                    (Relation::Read, Relation::Write)
                    | (Relation::Write, Relation::Read)
                    | (_, Relation::ReadWrite) => Relation::ReadWrite,
                    (kind, _) => kind,
                };
            }
        } else {
            self.links.push(Link {
                parent_row: neighbor.parent_row,
                row,
                relation: neighbor.relation,
                sites: neighbor.sites,
            });
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Selection {
    pub node: NodeId,
    pub row: Option<usize>,
}

#[derive(Default)]
pub(super) struct Graph {
    pub nodes: Vec<Card>,
    pub selection: Option<Selection>,
}

impl Graph {
    pub fn new(mut members: Vec<Member>) -> Self {
        members.sort_by_key(Member::is_type);
        let mut root = Card::new(None, 0, members);
        root.top = -root.height() / 2.;
        Self {
            nodes: vec![root],
            selection: None,
        }
    }

    fn ancestors(&self, node: NodeId) -> impl Iterator<Item = NodeId> {
        std::iter::successors(self.nodes.get(node).map(|_| node), |id| {
            self.nodes.get(*id)?.parent
        })
    }

    pub fn path(&self, node: NodeId) -> Vec<NodeId> {
        self.ancestors(node).collect()
    }

    pub fn repeated_at(&self, node: NodeId, member: &Member) -> Option<NodeId> {
        self.ancestors(node).skip(1).find(|id| {
            self.nodes.get(*id).is_some_and(|card| {
                card.members
                    .iter()
                    .any(|ancestor| ancestor.symbol_key() == member.symbol_key())
            })
        })
    }

    pub fn visible(&self) -> Vec<NodeId> {
        let mut visible = Vec::new();
        if !self.nodes.is_empty() {
            visible.push(0);
        }
        let mut index = 0;
        while let Some(card) = visible.get(index).and_then(|id| self.nodes.get(*id)) {
            for branch in [&card.callers, &card.dependencies] {
                if branch.open {
                    visible.extend(branch.children.iter().copied());
                }
            }
            index += 1;
        }
        visible
    }

    pub fn collapse(&mut self, id: NodeId, direction: Direction) {
        if let Some(node) = self.nodes.get_mut(id) {
            let branch = node.branch_mut(direction);
            branch.open = false;
            branch.loading = None;
        }
        if let Some(selection) = self.selection
            && !self.visible().contains(&selection.node)
        {
            self.selection = Some(Selection {
                node: id,
                row: None,
            });
        }
    }

    pub fn insert(&mut self, parent: NodeId, direction: Direction, mut neighbors: Vec<Neighbor>) {
        let Some(origin) = self.nodes.get(parent) else {
            return;
        };
        let depth = origin.depth
            + if direction == Direction::Incoming {
                -1
            } else {
                1
            };
        let mut groups = IndexMap::default();
        let whole_class = parent == 0 && origin.members.last().is_some_and(Member::is_type);
        let shown: HashSet<_> = origin.members.iter().map(Member::symbol_key).collect();
        // Type links land on the header. Store them after the numbered member rows.
        neighbors.sort_by_key(|neighbor| {
            (
                neighbor.member.is_type(),
                origin.row_order(neighbor.parent_row),
            )
        });
        for neighbor in neighbors {
            // A class-wide view already contains the internal uses of its own members.
            // Keep those edges for single-method views, including recursive calls.
            if (whole_class || neighbor.relation != Relation::Call)
                && shown.contains(&neighbor.member.symbol_key())
            {
                continue;
            }
            groups
                .entry(neighbor.member.card_key())
                .or_insert_with(|| Card::new(Some(parent), depth, Vec::new()))
                .add(neighbor);
        }
        let mut cards: Vec<_> = groups.into_values().collect();
        cards.sort_by_cached_key(|card| {
            (
                card.links
                    .iter()
                    .map(|link| origin.row_order(link.parent_row))
                    .min(),
                card.title(),
            )
        });
        let height = cards.iter().map(|card| card.height() + GAP).sum::<f32>() - GAP;
        let mut top = origin.top + (origin.height() - height) / 2.;
        // Reserve collapsed branches' positions too, so reopening one cannot cover a newer sibling.
        let mut occupied = self
            .nodes
            .iter()
            .filter(|card| card.depth == depth)
            .map(|card| (card.top - GAP, card.top + card.height() + GAP))
            .collect::<Vec<_>>();
        occupied.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut above = top;
        for &(start, end) in occupied.iter().rev() {
            if above < end && above + height > start {
                above = start - height;
            }
        }
        let mut below = top;
        for (start, end) in occupied {
            if below < end && below + height > start {
                below = end;
            }
        }
        top = if top - above < below - top {
            above
        } else {
            below
        };
        let start = self.nodes.len();
        for mut card in cards {
            card.top = top;
            top += card.height() + GAP;
            self.nodes.push(card);
        }
        let end = self.nodes.len();
        if let Some(card) = self.nodes.get_mut(parent) {
            let branch = card.branch_mut(direction);
            branch.children = (start..end).collect();
            branch.loaded = true;
            branch.open = true;
        }
    }

    pub fn highlighted(&self, visible: &[NodeId]) -> HashSet<(NodeId, usize)> {
        let mut active = HashSet::default();
        let Some(selection) = self.selection else {
            return active;
        };
        let Some(card) = self.nodes.get(selection.node) else {
            return active;
        };
        for row in 0..card.members.len() {
            if selection.row.is_none_or(|selected| selected == row) {
                active.insert((selection.node, row));
            }
        }
        // Walk the chosen path back to the root. Do not light up sibling branches
        // just because they share a method on one of its ancestors.
        let path = self.path(selection.node);
        for id in &path {
            if let Some(card) = self.nodes.get(*id)
                && let Some(parent) = card.parent
            {
                for link in &card.links {
                    if active.contains(&(*id, link.row)) {
                        active.insert((parent, link.parent_row));
                    }
                }
            }
        }
        for &id in visible {
            if let Some(card) = self.nodes.get(id)
                && let Some(parent) = card.parent
            {
                if parent != selection.node && path.contains(&parent) && parent != 0 {
                    continue;
                }
                if parent == 0
                    && selection.node != 0
                    && card.direction() == self.nodes.get(selection.node).and_then(Card::direction)
                {
                    continue;
                }
                for link in &card.links {
                    if active.contains(&(parent, link.parent_row)) {
                        active.insert((id, link.row));
                    }
                }
            }
        }
        active
    }

    pub fn filtered(
        &self,
        visible: &[NodeId],
        filter: Option<Relation>,
    ) -> HashSet<(NodeId, usize)> {
        let active = self.highlighted(visible);
        let Some(filter) = filter else { return active };
        let mut matching = HashSet::default();
        // A matching access may be several calls away. Keep the rows leading to it
        // so that the Path view never shows a floating card without its caller.
        for &id in visible.iter().rev() {
            let Some(card) = self.nodes.get(id) else {
                continue;
            };
            let Some(parent) = card.parent else { continue };
            let mut rows = Vec::new();
            for link in &card.links {
                if self.selection.is_some()
                    && !(active.contains(&(id, link.row))
                        && active.contains(&(parent, link.parent_row)))
                {
                    continue;
                }
                if link.relation.matches(Some(filter))
                    || matching.contains(&(id, link.row))
                    || self.selection.is_some_and(|selection| selection.node == id)
                {
                    rows.push((id, link.row));
                    matching.insert((parent, link.parent_row));
                }
            }
            matching.extend(rows);
        }
        matching
    }
}
