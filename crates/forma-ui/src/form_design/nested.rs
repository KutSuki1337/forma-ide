//! Native v3 only: one fixed root and one content-sized inner stack. Child
//! positions and the inner extent are computed, never editable coordinates.
use super::{clamp, Direction, Error, Node, HEIGHT, HISTORY, WIDTH};
use std::collections::VecDeque;

mod wire;

pub(super) const VERSION: u32 = 3;
const MAX_OUTER: usize = 4;
const MAX_INNER: usize = 4;
const MAX_BOXES: usize = 1 + MAX_OUTER + MAX_INNER;
const IN_ORDER: [u8; 4] = [0, 1, 2, 3];

pub(super) fn parse(text: &str) -> Result<State, Error> {
    wire::parse(text)
}

#[derive(Clone, Copy)]
struct StackStyle {
    id: u16,
    padding: u16,
    gap: u16,
}
impl StackStyle {
    fn valid(self) -> bool {
        self.id != 0 && (4..=32).contains(&self.padding) && self.gap <= 32
    }
}

enum OuterItem {
    Leaf(Node),
    Group,
}

struct Layout {
    root: StackStyle,
    root_size: (u16, u16),
    root_axis: Direction,
    inner: StackStyle,
    outer_items: Vec<OuterItem>,
    inner_items: Vec<Node>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct EditState {
    origin: (u16, u16),
    outer: [u8; MAX_OUTER],
    inner: [u8; MAX_INNER],
    inner_axis: Direction,
}
impl EditState {
    fn flipped(self) -> Self {
        Self {
            inner_axis: match self.inner_axis {
                Direction::Row => Direction::Column,
                Direction::Column => Direction::Row,
            },
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Root,
    Group,
    OuterLeaf(u8),
    InnerLeaf(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    at: (u16, u16),
    size: (u16, u16),
}
impl Area {
    fn child(self, axis: Direction, step: u32, pad: u16, size: (u16, u16)) -> Option<Self> {
        let (x, y) = axes(axis, (step, u32::from(pad)));
        Some(Self {
            at: (
                (u32::from(self.at.0) + x).try_into().ok()?,
                (u32::from(self.at.1) + y).try_into().ok()?,
            ),
            size,
        })
    }
    fn translate(self, dx: i32, dy: i32) -> Option<Self> {
        Some(Self {
            at: (
                (i32::from(self.at.0) + dx).try_into().ok()?,
                (i32::from(self.at.1) + dy).try_into().ok()?,
            ),
            ..self
        })
    }
    fn contains(self, point: (f32, f32)) -> bool {
        let (x, y) = (f32::from(self.at.0), f32::from(self.at.1));
        x <= point.0
            && point.0 < x + f32::from(self.size.0)
            && y <= point.1
            && point.1 < y + f32::from(self.size.1)
    }
}

#[derive(Clone, Copy)]
struct Placed {
    id: u16,
    source: Source,
    area: Area,
}

struct Projection {
    slots: [Option<Placed>; MAX_BOXES],
    len: usize,
}
impl Projection {
    fn new() -> Self {
        Self {
            slots: [None; MAX_BOXES],
            len: 0,
        }
    }
    fn push(&mut self, id: u16, source: Source, area: Area) -> Option<()> {
        *self.slots.get_mut(self.len)? = Some(Placed { id, source, area });
        self.len += 1;
        Some(())
    }
    fn iter(&self) -> impl DoubleEndedIterator<Item = &Placed> {
        self.slots[..self.len].iter().flatten()
    }
}

pub(crate) struct DrawItem<'a> {
    pub(crate) id: u16,
    pub(crate) at: (u16, u16),
    pub(crate) size: (u16, u16),
    pub(crate) leaf: Option<&'a Node>,
}

#[derive(Clone, Copy)]
pub(crate) enum Target {
    Root,
    Group(Direction),
    Leaf(Direction),
}

impl Layout {
    fn valid(&self) -> bool {
        if !self.root.valid()
            || !self.inner.valid()
            || !(32..=WIDTH).contains(&self.root_size.0)
            || !(20..=HEIGHT).contains(&self.root_size.1)
            || !(2..=MAX_OUTER).contains(&self.outer_items.len())
            || !(2..=MAX_INNER).contains(&self.inner_items.len())
            || self
                .outer_items
                .iter()
                .filter(|item| matches!(item, OuterItem::Group))
                .count()
                != 1
        {
            return false;
        }
        let leaves = self
            .outer_items
            .iter()
            .filter_map(|item| match item {
                OuterItem::Leaf(leaf) => Some(leaf),
                OuterItem::Group => None,
            })
            .chain(&self.inner_items);
        if !leaves.clone().all(Node::valid) {
            return false;
        }
        let mut ids = [0; MAX_BOXES];
        for (i, id) in [self.root.id, self.inner.id]
            .into_iter()
            .chain(leaves.map(|leaf| leaf.id))
            .enumerate()
        {
            if ids[..i].contains(&id) {
                return false;
            }
            ids[i] = id;
        }
        true
    }

    fn compute(&self, edit: EditState) -> Option<Projection> {
        if !permutation(&edit.outer, self.outer_items.len())
            || !permutation(&edit.inner, self.inner_items.len())
        {
            return None;
        }
        let inner_size = extent(
            self.inner,
            edit.inner_axis,
            self.inner_items.iter().map(size),
        )?;
        let outer_required = extent(
            self.root,
            self.root_axis,
            self.outer_items.iter().map(|item| match item {
                OuterItem::Leaf(leaf) => size(leaf),
                OuterItem::Group => inner_size,
            }),
        )?;
        let (w, h) = self.root_size;
        if outer_required.0 > w
            || outer_required.1 > h
            || u32::from(edit.origin.0) + u32::from(w) > u32::from(WIDTH)
            || u32::from(edit.origin.1) + u32::from(h) > u32::from(HEIGHT)
        {
            return None;
        }
        let root = Area {
            at: edit.origin,
            size: self.root_size,
        };
        let mut projection = Projection::new();
        projection.push(self.root.id, Source::Root, root)?;
        let mut outer_step = u32::from(self.root.padding);
        for &idx in &edit.outer[..self.outer_items.len()] {
            let item_size = match self.outer_items.get(usize::from(idx))? {
                OuterItem::Leaf(leaf) => size(leaf),
                OuterItem::Group => inner_size,
            };
            let area = root.child(self.root_axis, outer_step, self.root.padding, item_size)?;
            match self.outer_items.get(usize::from(idx))? {
                OuterItem::Leaf(leaf) => projection.push(leaf.id, Source::OuterLeaf(idx), area)?,
                OuterItem::Group => {
                    projection.push(self.inner.id, Source::Group, area)?;
                    let mut inner_step = u32::from(self.inner.padding);
                    for &idx in &edit.inner[..self.inner_items.len()] {
                        let leaf = self.inner_items.get(usize::from(idx))?;
                        let inner_area = area.child(
                            edit.inner_axis,
                            inner_step,
                            self.inner.padding,
                            size(leaf),
                        )?;
                        projection.push(leaf.id, Source::InnerLeaf(idx), inner_area)?;
                        inner_step += u32::from(axes(edit.inner_axis, size(leaf)).0)
                            + u32::from(self.inner.gap);
                    }
                }
            }
            outer_step += u32::from(axes(self.root_axis, item_size).0) + u32::from(self.root.gap);
        }
        Some(projection)
    }
}

fn permutation(order: &[u8; 4], len: usize) -> bool {
    let mut seen = 0u8;
    for &idx in &order[..len] {
        if usize::from(idx) >= len || seen & (1 << idx) != 0 {
            return false;
        }
        seen |= 1 << idx;
    }
    true
}

fn axes<T>(axis: Direction, (x, y): (T, T)) -> (T, T) {
    match axis {
        Direction::Row => (x, y),
        Direction::Column => (y, x),
    }
}

fn size(leaf: &Node) -> (u16, u16) {
    (leaf.width, leaf.height)
}

fn extent(
    style: StackStyle,
    axis: Direction,
    items: impl Iterator<Item = (u16, u16)>,
) -> Option<(u16, u16)> {
    let padding = 2 * u32::from(style.padding);
    let mut major = padding;
    let mut cross = 0;
    for (i, item) in items.enumerate() {
        let (m, c) = axes(axis, item);
        major += u32::from(m);
        if i != 0 {
            major += u32::from(style.gap);
        }
        cross = cross.max(u32::from(c));
    }
    Some(axes(
        axis,
        (major.try_into().ok()?, (cross + padding).try_into().ok()?),
    ))
}

#[derive(Clone, Copy)]
struct Revision {
    before: EditState,
    after: EditState,
    selected: u16,
}

pub(super) struct State {
    layout: Layout,
    current: EditState,
    baseline: EditState,
    projection: Projection,
    flip_fits: bool,
    undo: VecDeque<Revision>,
    redo: Vec<Revision>,
}
impl State {
    fn new(layout: Layout, origin: (u16, u16), inner_axis: Direction) -> Result<Self, Error> {
        if !layout.valid() {
            return Err(Error::Bounds);
        }
        let current = EditState {
            origin,
            outer: IN_ORDER,
            inner: IN_ORDER,
            inner_axis,
        };
        let projection = layout.compute(current).ok_or(Error::Bounds)?;
        let flip_fits = layout.compute(current.flipped()).is_some();
        Ok(Self {
            layout,
            current,
            baseline: current,
            projection,
            flip_fits,
            undo: VecDeque::with_capacity(HISTORY),
            redo: Vec::with_capacity(HISTORY),
        })
    }

    pub(super) fn export(&self) -> Result<String, Error> {
        wire::export(self)
    }
    pub(super) fn root_id(&self) -> u16 {
        self.layout.root.id
    }
    pub(super) fn inner_id(&self) -> u16 {
        self.layout.inner.id
    }
    pub(super) fn origin(&self) -> (u16, u16) {
        self.current.origin
    }
    pub(super) fn root_size(&self) -> (u16, u16) {
        self.layout.root_size
    }
    pub(super) fn inner_axis(&self) -> Direction {
        self.current.inner_axis
    }
    pub(super) fn flip_fits(&self) -> bool {
        self.flip_fits
    }
    pub(super) fn dirty(&self) -> bool {
        self.current != self.baseline
    }
    pub(super) fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub(super) fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub(super) fn pick(&self, point: (f32, f32)) -> Option<u16> {
        self.projection
            .iter()
            .rev()
            .find(|p| p.area.contains(point))
            .map(|p| p.id)
    }
    pub(super) fn cycle(&self, selected: Option<u16>, backward: bool) -> Option<u16> {
        let count = self.projection.len;
        let current = selected.and_then(|id| self.projection.iter().position(|p| p.id == id));
        let idx = match (current, backward) {
            (None, false) => 0,
            (None, true) => count - 1,
            (Some(i), false) => (i + 1) % count,
            (Some(i), true) => (i + count - 1) % count,
        };
        self.projection.slots[idx].map(|p| p.id)
    }
    pub(super) fn target(&self, id: u16) -> Option<Target> {
        match self.projection.iter().find(|p| p.id == id)?.source {
            Source::Root => Some(Target::Root),
            Source::Group => Some(Target::Group(self.layout.root_axis)),
            Source::OuterLeaf(_) => Some(Target::Leaf(self.layout.root_axis)),
            Source::InnerLeaf(_) => Some(Target::Leaf(self.inner_axis())),
        }
    }
    pub(super) fn items(&self, draft: Option<(u16, u16)>) -> impl Iterator<Item = DrawItem<'_>> {
        let (dx, dy) = draft.map_or((0, 0), |(x, y)| {
            (
                i32::from(x) - i32::from(self.origin().0),
                i32::from(y) - i32::from(self.origin().1),
            )
        });
        self.projection.iter().filter_map(move |p| {
            let area = p.area.translate(dx, dy)?;
            let leaf = match p.source {
                Source::Root | Source::Group => None,
                Source::OuterLeaf(idx) => match self.layout.outer_items.get(usize::from(idx))? {
                    OuterItem::Leaf(leaf) => Some(leaf),
                    OuterItem::Group => return None,
                },
                Source::InnerLeaf(idx) => Some(self.layout.inner_items.get(usize::from(idx))?),
            };
            Some(DrawItem {
                id: p.id,
                at: area.at,
                size: area.size,
                leaf,
            })
        })
    }

    pub(super) fn move_root(&mut self, id: u16, expected: (u16, u16), to: (u16, u16)) -> bool {
        if id != self.root_id() || expected != self.current.origin {
            return false;
        }
        self.commit(
            EditState {
                origin: to,
                ..self.current
            },
            id,
        )
    }
    pub(super) fn nudge(&mut self, id: u16, dx: i16, dy: i16) -> bool {
        let Some(source) = self
            .projection
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.source)
        else {
            return false;
        };
        let mut next = self.current;
        if source == Source::Root {
            let (w, h) = self.root_size();
            return self.move_root(
                id,
                next.origin,
                clamp(
                    w,
                    h,
                    f32::from(next.origin.0) + f32::from(dx),
                    f32::from(next.origin.1) + f32::from(dy),
                ),
            );
        }
        let (list, idx, axis) = match source {
            Source::Root => return false,
            Source::Group => {
                let Some(slot) = self
                    .layout
                    .outer_items
                    .iter()
                    .position(|item| matches!(item, OuterItem::Group))
                else {
                    return false;
                };
                (
                    &mut next.outer[..self.layout.outer_items.len()],
                    slot as u8,
                    self.layout.root_axis,
                )
            }
            Source::OuterLeaf(idx) => (
                &mut next.outer[..self.layout.outer_items.len()],
                idx,
                self.layout.root_axis,
            ),
            Source::InnerLeaf(idx) => (
                &mut next.inner[..self.layout.inner_items.len()],
                idx,
                self.inner_axis(),
            ),
        };
        let Some(before) = list.iter().position(|&slot| slot == idx) else {
            return false;
        };
        let delta = isize::from(axes(axis, (dx, dy)).0.signum());
        let after = before.saturating_add_signed(delta).min(list.len() - 1);
        list.swap(before, after);
        self.commit(next, id)
    }
    pub(super) fn flip(&mut self, id: u16) -> bool {
        id == self.inner_id() && self.flip_fits && self.commit(self.current.flipped(), id)
    }

    fn apply(&mut self, from: EditState, next: EditState) -> bool {
        if self.current != from || from == next {
            return false;
        }
        let Some(projected) = self.layout.compute(next) else {
            return false;
        };
        // Both views of the shape are ready before the visible state changes.
        self.flip_fits = self.layout.compute(next.flipped()).is_some();
        self.current = next;
        self.projection = projected;
        true
    }
    fn commit(&mut self, after: EditState, selected: u16) -> bool {
        let before = self.current;
        if !self.apply(before, after) {
            return false;
        }
        if self.undo.len() == HISTORY {
            self.undo.pop_front();
        }
        self.undo.push_back(Revision {
            before,
            after,
            selected,
        });
        self.redo.clear();
        true
    }
    pub(super) fn undo(&mut self) -> Option<u16> {
        let revision = self.undo.back().copied()?;
        if !self.apply(revision.after, revision.before) {
            return None;
        }
        self.undo.pop_back();
        self.redo.push(revision);
        Some(revision.selected)
    }
    pub(super) fn redo(&mut self) -> Option<u16> {
        let revision = self.redo.last().copied()?;
        if !self.apply(revision.before, revision.after) {
            return None;
        }
        self.redo.pop();
        self.undo.push_back(revision);
        Some(revision.selected)
    }
}

#[cfg(test)]
mod tests;
