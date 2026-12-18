//! A local, inert copy of one native form. No file, program, asset or callback
//! is part of this schema or of a layout edit.
use crate::layout::Rect;
use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::VecDeque, fmt, marker::PhantomData, path::Path};

pub(crate) const MAX_BYTES: usize = 32 * 1024;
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
        (
            x.round().clamp(0., f32::from(WIDTH - self.width)) as u16,
            y.round().clamp(0., f32::from(HEIGHT - self.height)) as u16,
        )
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

pub(crate) struct Panel {
    nodes: Vec<Node>, // paint order, back to front
    baseline: Vec<(u16, u16)>,
    pub(crate) selection: Option<u16>,
    pub(crate) preview: bool,
    // Some(exit_application) while asking to discard this copy.
    pub(crate) confirm: Option<bool>,
    pub(crate) no_tab: bool,
    drag: Option<Drag>,
    undo: VecDeque<Move>,
    redo: Vec<Move>,
}

impl Panel {
    pub(crate) fn parse(text: &str) -> Result<Self, Error> {
        if text.len() > MAX_BYTES {
            return Err(Error::Size);
        }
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
        let baseline = nodes.iter().map(Node::point).collect();
        let selection = nodes.first().map(|n| n.id);
        Ok(Self {
            nodes,
            baseline,
            selection,
            preview: false,
            confirm: None,
            no_tab: false,
            drag: None,
            undo: VecDeque::new(),
            redo: Vec::new(),
        })
    }

    pub(crate) fn export(&self) -> Result<String, Error> {
        let mut json = serde_json::to_string_pretty(&Output {
            format: FORMAT,
            version: VERSION,
            canvas: Canvas {
                width: WIDTH,
                height: HEIGHT,
            },
            components: &self.nodes,
        })
        .map_err(|_| Error::Wire)?;
        json.push('\n');
        if json.len() > MAX_BYTES {
            return Err(Error::Size);
        }
        Ok(json)
    }

    pub(crate) fn nodes(&self) -> &[Node] {
        &self.nodes
    }
    pub(crate) fn displayed(&self, n: &Node) -> (u16, u16) {
        self.drag
            .filter(|d| d.action.id == n.id)
            .map_or(n.point(), |d| d.action.after)
    }
    pub(crate) fn dirty(&self) -> bool {
        self.nodes
            .iter()
            .map(Node::point)
            .ne(self.baseline.iter().copied())
    }
    pub(crate) fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub(crate) fn can_redo(&self) -> bool {
        !self.redo.is_empty()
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
        let found = self.nodes.iter().rev().find(|n| {
            Rect::new(
                f32::from(n.x),
                f32::from(n.y),
                f32::from(n.width),
                f32::from(n.height),
            )
            .contains(p.0, p.1)
        });
        self.selection = found.map(|n| n.id);
        self.drag = found.map(|n| Drag {
            mouse_start: p,
            action: Move {
                id: n.id,
                before: n.point(),
                after: n.point(),
            },
        });
    }

    pub(crate) fn drag_to(&mut self, p: (f32, f32)) {
        if !p.0.is_finite() || !p.1.is_finite() {
            return;
        }
        if let Some(d) = &mut self.drag {
            if let Some(n) = self.nodes.iter().find(|n| n.id == d.action.id) {
                let (x, y) = d.action.before;
                d.action.after = n.clamp(
                    f32::from(x) + p.0 - d.mouse_start.0,
                    f32::from(y) + p.1 - d.mouse_start.1,
                );
            }
        }
    }

    pub(crate) fn finish_drag(&mut self) {
        if let Some(d) = self.drag.take() {
            self.commit(d.action);
        }
    }

    pub(crate) fn toggle_preview(&mut self) {
        self.cancel_drag();
        self.preview = !self.preview;
    }
    pub(crate) fn cycle_node(&mut self, back: bool) {
        if self.preview || self.dragging() || self.nodes.is_empty() {
            return;
        }
        let count = self.nodes.len();
        let at = self
            .selection
            .and_then(|id| self.nodes.iter().position(|n| n.id == id));
        let at = match (at, back) {
            (None, false) => 0,
            (None, true) => count - 1,
            (Some(i), false) => (i + 1) % count,
            (Some(i), true) => (i + count - 1) % count,
        };
        self.selection = Some(self.nodes[at].id);
    }
    pub(crate) fn nudge(&mut self, dx: i16, dy: i16) {
        if self.preview || self.dragging() || self.confirm.is_some() {
            return;
        }
        if let Some(n) = self.nodes.iter().find(|n| Some(n.id) == self.selection) {
            self.commit(Move {
                id: n.id,
                before: n.point(),
                after: n.clamp(
                    f32::from(n.x) + f32::from(dx),
                    f32::from(n.y) + f32::from(dy),
                ),
            });
        }
    }
    fn place(&mut self, id: u16, point: (u16, u16)) {
        if let Some(n) = self.nodes.iter_mut().find(|n| n.id == id) {
            (n.x, n.y) = point;
            self.selection = Some(id);
        }
    }
    fn commit(&mut self, action: Move) {
        if action.before == action.after {
            return;
        }
        self.place(action.id, action.after);
        if self.undo.len() == HISTORY {
            self.undo.pop_front();
        }
        self.undo.push_back(action);
        self.redo.clear();
        self.no_tab = false;
    }
    pub(crate) fn undo(&mut self) {
        self.cancel_drag();
        if let Some(m) = self.undo.pop_back() {
            self.place(m.id, m.before);
            self.redo.push(m);
        }
    }
    pub(crate) fn redo(&mut self) {
        self.cancel_drag();
        if let Some(m) = self.redo.pop() {
            self.place(m.id, m.after);
            self.undo.push_back(m);
        }
    }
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
        let tools = std::array::from_fn(|i| {
            let width = ((p.w - 24. - 18.) / 4.).clamp(1., 124.);
            Rect::new(p.x + 12. + i as f32 * (width + 6.), p.y + 43., width, 27.)
        });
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
    pub(crate) fn form_point(self, point: (f32, f32)) -> Option<(f32, f32)> {
        (self.fit > 0.).then(|| {
            (
                (point.0 - self.board.x) / self.fit,
                (point.1 - self.board.y) / self.fit,
            )
        })
    }
    pub(crate) fn component(self, p: (u16, u16), n: &Node) -> Rect {
        Rect::new(
            self.board.x + f32::from(p.0) * self.fit,
            self.board.y + f32::from(p.1) * self.fit,
            f32::from(n.width) * self.fit,
            f32::from(n.height) * self.fit,
        )
    }
    pub(crate) fn fit(self) -> f32 {
        self.fit
    }
}

#[cfg(test)]
mod tests;
