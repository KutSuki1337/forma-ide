//! A local, inert copy of one native form. No file, program, asset or callback
//! is part of this schema or of a layout edit.
use crate::layout::Rect;
use serde::de::{value::MapAccessDeserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::VecDeque, fmt, marker::PhantomData, path::Path};
mod html;
mod nested;
mod stack;
pub(crate) use html::{import_generated_html, HtmlImportError};
pub(crate) use nested::Target as NestedTarget;
pub(crate) use stack::Direction;
use stack::Stack;

pub(crate) const MAX_BYTES: usize = 32 * 1024;
pub(crate) const MAX_HTML_BYTES: usize = html::MAX_BYTES;
const MAX_NODES: usize = 32;
const HISTORY: usize = 64;
const FORMAT: &str = "forma-native-form";
const VERSION: u32 = 1;
const WIDTH: u16 = 480;
const HEIGHT: u16 = 320;

pub(crate) fn supports_path(path: Option<&Path>) -> bool {
    path.and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".forma-form.json"))
}

// Build the first document from the same strict v2 codec as ordinary files.
// A real stack with two inert children is editable without inventing a path
// or relying on a component library or an external sample file.
pub(crate) fn starter_json() -> Result<String, Error> {
    const STARTER: &str = r#"{
      "format": "forma-native-form", "version": 2,
      "canvas": {"width":480, "height":320},
      "stack": {"id":1,"x":48,"y":48,"width":288,"height":132,"direction":"row","padding":12,"gap":8,
        "children": [
          {"id":2,"kind":"label","width":104,"height":28,"text":"Sample label"},
          {"id":3,"kind":"button","width":96,"height":36,"text":"Sample button"}
        ]
      }
    }"#;
    Panel::parse(STARTER)?.export()
}

// serde struct visitors can also accept positional sequences. Require an
// object explicitly at each level, then let its typed visitor reject duplicate,
// missing and unknown fields. Do not round-trip via a Value/map that loses keys.
struct Object<T>(T);
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct RequireObject<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for RequireObject<T> {
            type Value = Object<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named form object")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }
        d.deserialize_map(RequireObject(PhantomData))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Label,
    Button,
}
fn read_kind<'de, D: Deserializer<'de>>(d: D) -> Result<Kind, D::Error> {
    match String::deserialize(d)?.as_str() {
        "label" => Ok(Kind::Label),
        "button" => Ok(Kind::Button),
        _ => Err(serde::de::Error::custom("unsupported form component")),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Canvas {
    width: u16,
    height: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Node {
    pub(crate) id: u16,
    #[serde(deserialize_with = "read_kind")]
    pub(crate) kind: Kind,
    x: u16,
    y: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) text: String,
}
impl Node {
    fn point(&self) -> (u16, u16) {
        (self.x, self.y)
    }
    fn clamp(&self, x: f32, y: f32) -> (u16, u16) {
        clamp(self.width, self.height, x, y)
    }
    fn valid(&self) -> bool {
        self.id != 0
            && self.width >= 32
            && self.height >= 20
            && u32::from(self.x) + u32::from(self.width) <= u32::from(WIDTH)
            && u32::from(self.y) + u32::from(self.height) <= u32::from(HEIGHT)
            && self.text.len() <= 480
            && self.text.chars().count() <= 120
            && !self.text.chars().any(|c| {
                c.is_control()
                    || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
    }
}
fn clamp(width: u16, height: u16, x: f32, y: f32) -> (u16, u16) {
    (
        x.round().clamp(0., f32::from(WIDTH - width)) as u16,
        y.round().clamp(0., f32::from(HEIGHT - height)) as u16,
    )
}

// Probe only the discriminant without materializing a map. A second typed
// parse enforces the exact selected version, including every nested key.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: String,
    version: u32,
    #[serde(rename = "canvas")]
    _canvas: IgnoredAny,
    #[serde(rename = "components")]
    _components: Option<IgnoredAny>,
    #[serde(rename = "stack")]
    _stack: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    format: String,
    version: u32,
    canvas: Object<Canvas>,
    components: Vec<Object<Node>>,
}
#[derive(Serialize)]
struct Output<'a> {
    format: &'static str,
    version: u32,
    canvas: Canvas,
    components: &'a [Node],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Size,
    Wire,
    Version,
    Bounds,
}

#[derive(Clone, Copy)]
struct Move {
    id: u16,
    before: (u16, u16),
    after: (u16, u16),
}
#[derive(Clone, Copy)]
struct Drag {
    action: Move,
    mouse_start: (f32, f32),
}

#[derive(Clone, Copy)]
enum Edit {
    Move(Move),
    Reorder {
        id: u16,
        other: u16,
        before: usize,
        after: usize,
    },
}

enum Baseline {
    Flat(Vec<(u16, u16)>),
    Stack { point: (u16, u16), order: Vec<u16> },
}

#[derive(Clone, Copy)]
pub(crate) enum ExportNote {
    TabLimit,
    HtmlCreated,
    HtmlFailed,
}

pub(crate) struct Panel {
    nodes: Vec<Node>, // paint order, back to front
    stack: Option<Stack>,
    baseline: Baseline,
    // Exclusively v3. `new` remains legacy-only; v3 never populates its
    // v1/v2 nodes, stack, or history and cannot enter their codecs.
    nested: Option<Box<nested::State>>,
    pub(crate) selection: Option<u16>,
    pub(crate) preview: bool,
    // Some(exit_application) while asking to discard this copy.
    pub(crate) confirm: Option<bool>,
    pub(crate) export_note: Option<ExportNote>,
    drag: Option<Drag>,
    undo: VecDeque<Edit>,
    redo: Vec<Edit>,
}

impl Panel {
    pub(crate) fn parse(text: &str) -> Result<Self, Error> {
        if text.len() > MAX_BYTES {
            return Err(Error::Size);
        }
        let Object(header) =
            serde_json::from_str::<Object<Header>>(text).map_err(|_| Error::Wire)?;
        if header.format != FORMAT {
            return Err(Error::Version);
        }
        match header.version {
            VERSION => Self::parse_flat(text),
            stack::VERSION => {
                let (s, nodes) = stack::parse(text)?;
                Ok(Self::new(nodes, Some(s)))
            }
            nested::VERSION => {
                let layout = nested::parse(text)?;
                let mut panel = Self::new(Vec::new(), None);
                panel.selection = Some(layout.root_id());
                panel.nested = Some(Box::new(layout));
                Ok(panel)
            }
            _ => Err(Error::Version),
        }
    }

    fn parse_flat(text: &str) -> Result<Self, Error> {
        let Object(wire) = serde_json::from_str::<Object<Wire>>(text).map_err(|_| Error::Wire)?;
        if wire.format != FORMAT || wire.version != VERSION {
            return Err(Error::Version);
        }
        if wire.canvas.0
            != (Canvas {
                width: WIDTH,
                height: HEIGHT,
            })
            || wire.components.len() > MAX_NODES
        {
            return Err(Error::Bounds);
        }
        let mut nodes: Vec<Node> = Vec::with_capacity(wire.components.len());
        for Object(node) in wire.components {
            if !node.valid() || nodes.iter().any(|old| old.id == node.id) {
                return Err(Error::Bounds);
            }
            nodes.push(node);
        }
        Ok(Self::new(nodes, None))
    }

    fn new(nodes: Vec<Node>, stack: Option<Stack>) -> Self {
        let baseline = match stack {
            Some(s) => Baseline::Stack {
                point: s.point(),
                order: nodes.iter().map(|n| n.id).collect(),
            },
            None => Baseline::Flat(nodes.iter().map(Node::point).collect()),
        };
        let selection = stack.map(|s| s.id).or_else(|| nodes.first().map(|n| n.id));
        Self {
            nodes,
            stack,
            baseline,
            nested: None,
            selection,
            preview: false,
            confirm: None,
            export_note: None,
            drag: None,
            undo: VecDeque::new(),
            redo: Vec::new(),
        }
    }

    pub(crate) fn export(&self) -> Result<String, Error> {
        let mut json = if let Some(layout) = &self.nested {
            layout.export()?
        } else if let Some(s) = &self.stack {
            stack::export(s, &self.nodes)?
        } else {
            serde_json::to_string_pretty(&Output {
                format: FORMAT,
                version: VERSION,
                canvas: Canvas {
                    width: WIDTH,
                    height: HEIGHT,
                },
                components: &self.nodes,
            })
            .map_err(|_| Error::Wire)?
        };
        json.push('\n');
        if json.len() > MAX_BYTES {
            return Err(Error::Size);
        }
        Ok(json)
    }

    pub(crate) fn supports_html(&self) -> bool {
        self.nested.is_none() && self.stack.is_some()
    }

    pub(crate) fn export_html(&self) -> Result<String, Error> {
        if self.nested.is_some() {
            return Err(Error::Version);
        }
        html::render(self.stack.ok_or(Error::Version)?, &self.nodes)
    }

    pub(crate) fn nested_axis(&self) -> Option<Direction> {
        self.nested.as_deref().map(nested::State::inner_axis)
    }
    pub(crate) fn nested_flip_fits(&self) -> bool {
        self.nested.as_deref().is_some_and(nested::State::flip_fits)
    }
    pub(crate) fn can_flip_inner(&self) -> bool {
        !self.preview
            && !self.dragging()
            && self.confirm.is_none()
            && self
                .nested
                .as_ref()
                .is_some_and(|n| self.selection == Some(n.inner_id()) && n.flip_fits())
    }
    pub(crate) fn flip_inner(&mut self) {
        if self.can_flip_inner()
            && self.nested.as_mut().is_some_and(|n| {
                let id = n.inner_id();
                n.flip(id)
            })
        {
            self.export_note = None;
        }
    }
    pub(crate) fn nested_target(&self) -> Option<NestedTarget> {
        self.nested.as_ref()?.target(self.selection?)
    }
    pub(crate) fn nested_items(&self) -> impl Iterator<Item = nested::DrawItem<'_>> {
        let draft = self.drag.map(|drag| drag.action.after);
        self.nested.iter().flat_map(move |n| n.items(draft))
    }

    pub(crate) fn nodes(&self) -> &[Node] {
        &self.nodes
    }
    fn draft(&self, id: u16, committed: (u16, u16)) -> (u16, u16) {
        self.drag
            .filter(|d| d.action.id == id)
            .map_or(committed, |d| d.action.after)
    }
    pub(crate) fn displayed_stack(&self) -> Option<Stack> {
        self.stack.map(|mut s| {
            (s.x, s.y) = self.draft(s.id, s.point());
            s
        })
    }
    pub(crate) fn displayed(&self, n: &Node) -> (u16, u16) {
        if let Some(s) = self.displayed_stack() {
            return s.child_origin(&self.nodes, n.id).unwrap_or(s.point());
        }
        self.draft(n.id, n.point())
    }
    pub(crate) fn dirty(&self) -> bool {
        if let Some(n) = &self.nested {
            return n.dirty();
        }
        match &self.baseline {
            Baseline::Flat(points) => self
                .nodes
                .iter()
                .map(Node::point)
                .ne(points.iter().copied()),
            Baseline::Stack { point, order } => {
                self.stack.map(Stack::point) != Some(*point)
                    || self.nodes.iter().map(|n| n.id).ne(order.iter().copied())
            }
        }
    }
    pub(crate) fn can_undo(&self) -> bool {
        self.nested
            .as_deref()
            .map_or(!self.undo.is_empty(), nested::State::can_undo)
    }
    pub(crate) fn can_redo(&self) -> bool {
        self.nested
            .as_deref()
            .map_or(!self.redo.is_empty(), nested::State::can_redo)
    }
    pub(crate) fn dragging(&self) -> bool {
        self.drag.is_some()
    }
    pub(crate) fn cancel_drag(&mut self) -> bool {
        self.drag.take().is_some()
    }

    pub(crate) fn begin_drag(&mut self, p: (f32, f32)) {
        if self.preview || self.confirm.is_some() || !p.0.is_finite() || !p.1.is_finite() {
            return;
        }
        self.cancel_drag();
        if let Some(n) = &self.nested {
            self.selection = n.pick(p);
            let root = n.root_id();
            let at = n.origin();
            if self.selection == Some(root) {
                self.select_drag(root, at, p);
            }
            return;
        }
        if let Some(s) = self.stack {
            self.selection = None;
            if contains(s.point(), s.width, s.height, p) {
                if let Some(n) = self
                    .nodes
                    .iter()
                    .rev()
                    .find(|n| contains(self.displayed(n), n.width, n.height, p))
                {
                    // A child is selected, never given free coordinates.
                    self.selection = Some(n.id);
                } else {
                    self.select_drag(s.id, s.point(), p);
                }
            }
            return;
        }
        let found = self
            .nodes
            .iter()
            .rev()
            .find(|n| contains(n.point(), n.width, n.height, p));
        self.selection = None;
        if let Some(n) = found {
            self.select_drag(n.id, n.point(), p);
        }
    }

    fn select_drag(&mut self, id: u16, at: (u16, u16), p: (f32, f32)) {
        self.selection = Some(id);
        self.drag = Some(Drag {
            mouse_start: p,
            action: Move {
                id,
                before: at,
                after: at,
            },
        });
    }

    pub(crate) fn drag_to(&mut self, p: (f32, f32)) {
        if !p.0.is_finite() || !p.1.is_finite() {
            return;
        }
        if let Some(d) = &mut self.drag {
            let size = if let Some(n) = &self.nested {
                (n.root_id() == d.action.id).then(|| n.root_size())
            } else if let Some(s) = self.stack {
                (s.id == d.action.id).then_some((s.width, s.height))
            } else {
                self.nodes
                    .iter()
                    .find(|n| n.id == d.action.id)
                    .map(|n| (n.width, n.height))
            };
            if let Some((w, h)) = size {
                let (x, y) = d.action.before;
                d.action.after = clamp(
                    w,
                    h,
                    f32::from(x) + p.0 - d.mouse_start.0,
                    f32::from(y) + p.1 - d.mouse_start.1,
                );
            }
        }
    }

    pub(crate) fn finish_drag(&mut self) {
        if let Some(d) = self.drag.take() {
            if let Some(n) = &mut self.nested {
                let move_edit = d.action;
                if n.move_root(move_edit.id, move_edit.before, move_edit.after) {
                    self.export_note = None;
                }
            } else {
                self.commit(Edit::Move(d.action));
            }
        }
    }

    pub(crate) fn toggle_preview(&mut self) {
        self.cancel_drag();
        self.preview = !self.preview;
    }
    pub(crate) fn cycle_node(&mut self, back: bool) {
        if self.preview || self.dragging() {
            return;
        }
        if let Some(n) = &self.nested {
            self.selection = n.cycle(self.selection, back);
            return;
        }
        if self.nodes.is_empty() {
            return;
        }
        let count = self.nodes.len() + usize::from(self.stack.is_some());
        let mut ids = self
            .stack
            .map(|s| s.id)
            .into_iter()
            .chain(self.nodes.iter().map(|n| n.id));
        let at = self
            .selection
            .and_then(|id| ids.clone().position(|n| n == id));
        let at = match (at, back) {
            (None, false) => 0,
            (None, true) => count - 1,
            (Some(i), false) => (i + 1) % count,
            (Some(i), true) => (i + count - 1) % count,
        };
        self.selection = ids.nth(at);
    }
    pub(crate) fn nudge(&mut self, dx: i16, dy: i16) {
        if self.preview || self.dragging() || self.confirm.is_some() {
            return;
        }
        if let Some(n) = &mut self.nested {
            if self.selection.is_some_and(|id| n.nudge(id, dx, dy)) {
                self.export_note = None;
            }
            return;
        }
        if let Some(s) = self.stack {
            if self.selection == Some(s.id) {
                self.commit(Edit::Move(Move {
                    id: s.id,
                    before: s.point(),
                    after: clamp(
                        s.width,
                        s.height,
                        f32::from(s.x) + f32::from(dx),
                        f32::from(s.y) + f32::from(dy),
                    ),
                }));
            } else if let Some((before, n)) = self
                .nodes
                .iter()
                .enumerate()
                .find(|(_, n)| Some(n.id) == self.selection)
            {
                let step = isize::from(s.movement_axis(dx, dy).signum());
                let after = before.saturating_add_signed(step).min(self.nodes.len() - 1);
                self.commit(Edit::Reorder {
                    id: n.id,
                    other: self.nodes[after].id,
                    before,
                    after,
                });
            }
            return;
        }
        if let Some(n) = self.nodes.iter().find(|n| Some(n.id) == self.selection) {
            self.commit(Edit::Move(Move {
                id: n.id,
                before: n.point(),
                after: n.clamp(
                    f32::from(n.x) + f32::from(dx),
                    f32::from(n.y) + f32::from(dy),
                ),
            }));
        }
    }

    fn apply(&mut self, action: Edit, forward: bool) -> bool {
        let id = match action {
            Edit::Move(Move { id, before, after }) => {
                let (expected, point) = if forward {
                    (before, after)
                } else {
                    (after, before)
                };
                if expected == point {
                    return false;
                }
                if let Some(s) = &mut self.stack {
                    if s.id != id || s.point() != expected {
                        return false;
                    }
                    (s.x, s.y) = point;
                } else {
                    let Some(n) = self
                        .nodes
                        .iter_mut()
                        .find(|n| n.id == id && n.point() == expected)
                    else {
                        return false;
                    };
                    (n.x, n.y) = point;
                }
                id
            }
            Edit::Reorder {
                id,
                other,
                before,
                after,
            } => {
                let (from, to) = if forward {
                    (before, after)
                } else {
                    (after, before)
                };
                if self.stack.is_none()
                    || from.abs_diff(to) != 1
                    || self.nodes.get(from).is_none_or(|n| n.id != id)
                    || self.nodes.get(to).is_none_or(|n| n.id != other)
                {
                    return false;
                }
                self.nodes.swap(from, to);
                id
            }
        };
        self.selection = Some(id);
        true
    }
    fn commit(&mut self, action: Edit) {
        if !self.apply(action, true) {
            return;
        }
        if self.undo.len() == HISTORY {
            self.undo.pop_front();
        }
        self.undo.push_back(action);
        self.redo.clear();
        self.export_note = None;
    }
    pub(crate) fn undo(&mut self) {
        self.cancel_drag();
        if let Some(n) = &mut self.nested {
            if let Some(id) = n.undo() {
                self.selection = Some(id);
                self.export_note = None;
            }
            return;
        }
        if let Some(m) = self.undo.back().copied() {
            if self.apply(m, false) {
                self.undo.pop_back();
                self.redo.push(m);
            }
        }
    }
    pub(crate) fn redo(&mut self) {
        self.cancel_drag();
        if let Some(n) = &mut self.nested {
            if let Some(id) = n.redo() {
                self.selection = Some(id);
                self.export_note = None;
            }
            return;
        }
        if let Some(m) = self.redo.last().copied() {
            if self.apply(m, true) {
                self.redo.pop();
                self.undo.push_back(m);
            }
        }
    }
}

fn contains(p: (u16, u16), w: u16, h: u16, point: (f32, f32)) -> bool {
    Rect::new(f32::from(p.0), f32::from(p.1), f32::from(w), f32::from(h)).contains(point.0, point.1)
}

/// One logical layout for painting and pointer projection, regardless of
/// device scale. The overlay never changes the underlying editor layout.
#[derive(Clone, Copy)]
pub(crate) struct Geometry {
    pub(crate) panel: Rect,
    pub(crate) board: Rect,
    pub(crate) tools: [Rect; 4],
    pub(crate) close: Rect,
    fit: f32,
}
impl Geometry {
    pub(crate) fn new(bounds: Rect) -> Self {
        let w = (bounds.w - 24.).clamp(1., 800.);
        let h = (bounds.h - 24.).clamp(1., 570.);
        let p = Rect::new((bounds.w - w) * 0.5, (bounds.h - h) * 0.5, w, h);
        let tools = form_tools(p);
        let space = Rect::new(p.x + 12., p.y + 80., p.w - 24., p.h - 110.);
        let fit = (space.w / f32::from(WIDTH))
            .min(space.h / f32::from(HEIGHT))
            .min(1.);
        let (bw, bh) = (f32::from(WIDTH) * fit, f32::from(HEIGHT) * fit);
        let board = Rect::new(
            space.x + (space.w - bw) * 0.5,
            space.y + (space.h - bh) * 0.5,
            bw,
            bh,
        );
        Self {
            panel: p,
            board,
            tools,
            close: Rect::new(p.right() - 65., p.y + 8., 55., 27.),
            fit,
        }
    }
    pub(crate) fn html_tools(self) -> [Rect; 5] {
        form_tools(self.panel)
    }
    pub(crate) fn form_point(self, point: (f32, f32)) -> Option<(f32, f32)> {
        (self.fit > 0.).then(|| {
            (
                (point.0 - self.board.x) / self.fit,
                (point.1 - self.board.y) / self.fit,
            )
        })
    }
    pub(crate) fn component(self, p: (u16, u16), n: &Node) -> Rect {
        self.area(p, n.width, n.height)
    }
    pub(crate) fn area(self, p: (u16, u16), width: u16, height: u16) -> Rect {
        Rect::new(
            self.board.x + f32::from(p.0) * self.fit,
            self.board.y + f32::from(p.1) * self.fit,
            f32::from(width) * self.fit,
            f32::from(height) * self.fit,
        )
    }
    pub(crate) fn fit(self) -> f32 {
        self.fit
    }
}

fn form_tools<const N: usize>(p: Rect) -> [Rect; N] {
    let n = N as f32;
    let width = ((p.w - 24. - (n - 1.) * 6.) / n).clamp(1., 124.);
    std::array::from_fn(|i| Rect::new(p.x + 12. + i as f32 * (width + 6.), p.y + 43., width, 27.))
}

#[cfg(test)]
mod html_tests;
#[cfg(test)]
mod stack_tests;
#[cfg(test)]
mod tests;
