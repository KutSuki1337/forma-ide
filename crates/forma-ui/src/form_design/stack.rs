//! The only v2 nesting: one fixed row/column stack of inert leaves. Slots
//! are derived from child order, never accepted as stored child coordinates.
use super::{read_kind, Canvas, Error, Kind, Node, Object, FORMAT, HEIGHT, WIDTH};
use serde::{Deserialize, Deserializer, Serialize};

pub(super) const VERSION: u32 = 2;
const MAX_CHILDREN: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Direction {
    Row,
    Column,
}
fn read_direction<'de, D: Deserializer<'de>>(d: D) -> Result<Direction, D::Error> {
    match String::deserialize(d)?.as_str() {
        "row" => Ok(Direction::Row),
        "column" => Ok(Direction::Column),
        _ => Err(serde::de::Error::custom("unsupported stack direction")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    format: String,
    version: u32,
    canvas: Object<Canvas>,
    stack: Object<WireStack>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireStack {
    id: u16,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    #[serde(deserialize_with = "read_direction")]
    direction: Direction,
    padding: u16,
    gap: u16,
    children: Vec<Object<WireChild>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireChild {
    id: u16,
    #[serde(deserialize_with = "read_kind")]
    kind: Kind,
    width: u16,
    height: u16,
    text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Stack {
    pub(crate) id: u16,
    pub(crate) x: u16,
    pub(crate) y: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) direction: Direction,
    padding: u16,
    gap: u16,
}

#[derive(Serialize)]
struct Output<'a> {
    format: &'static str,
    version: u32,
    canvas: Canvas,
    stack: StackOutput<'a>,
}
#[derive(Serialize)]
struct StackOutput<'a> {
    #[serde(flatten)]
    frame: &'a Stack,
    children: Vec<ChildOutput<'a>>,
}
#[derive(Serialize)]
struct ChildOutput<'a> {
    id: u16,
    kind: Kind,
    width: u16,
    height: u16,
    text: &'a str,
}

pub(super) fn parse(text: &str) -> Result<(Stack, Vec<Node>), Error> {
    let Object(wire) = serde_json::from_str::<Object<Wire>>(text).map_err(|_| Error::Wire)?;
    if wire.format != FORMAT || wire.version != VERSION {
        return Err(Error::Version);
    }
    let Object(s) = wire.stack;
    if wire.canvas.0
        != (Canvas {
            width: WIDTH,
            height: HEIGHT,
        })
        || !(1..=MAX_CHILDREN).contains(&s.children.len())
    {
        return Err(Error::Bounds);
    }
    let stack = Stack {
        id: s.id,
        x: s.x,
        y: s.y,
        width: s.width,
        height: s.height,
        direction: s.direction,
        padding: s.padding,
        gap: s.gap,
    };
    if stack.id == 0
        || stack.width < 32
        || stack.height < 20
        || u32::from(stack.x) + u32::from(stack.width) > u32::from(WIDTH)
        || u32::from(stack.y) + u32::from(stack.height) > u32::from(HEIGHT)
        || !(4..=32).contains(&stack.padding)
        || stack.gap > 32
    {
        return Err(Error::Bounds);
    }
    let mut nodes: Vec<Node> = Vec::with_capacity(s.children.len());
    for Object(child) in s.children {
        let n = Node {
            id: child.id,
            kind: child.kind,
            x: 0,
            y: 0,
            width: child.width,
            height: child.height,
            text: child.text,
        };
        if !n.valid() || n.id == stack.id || nodes.iter().any(|old| old.id == n.id) {
            return Err(Error::Bounds);
        }
        nodes.push(n);
    }
    let extents = nodes.iter().map(|n| stack.axes(n.width, n.height));
    let major = extents
        .clone()
        .map(|(major, _)| u32::from(major))
        .sum::<u32>();
    let cross = extents
        .map(|(_, cross)| u32::from(cross))
        .max()
        .unwrap_or(0);
    let padding = 2 * u32::from(stack.padding);
    let gaps = (nodes.len().saturating_sub(1) as u32) * u32::from(stack.gap);
    let (main_limit, cross_limit) = stack.axes(stack.width, stack.height);
    if major + gaps + padding > u32::from(main_limit) || cross + padding > u32::from(cross_limit) {
        return Err(Error::Bounds);
    }
    Ok((stack, nodes))
}

pub(super) fn export(stack: &Stack, nodes: &[Node]) -> Result<String, Error> {
    serde_json::to_string_pretty(&Output {
        format: FORMAT,
        version: VERSION,
        canvas: Canvas {
            width: WIDTH,
            height: HEIGHT,
        },
        stack: StackOutput {
            frame: stack,
            children: nodes
                .iter()
                .map(|n| ChildOutput {
                    id: n.id,
                    kind: n.kind,
                    width: n.width,
                    height: n.height,
                    text: &n.text,
                })
                .collect(),
        },
    })
    .map_err(|_| Error::Wire)
}

impl Stack {
    fn axes<T>(self, x: T, y: T) -> (T, T) {
        match self.direction {
            Direction::Row => (x, y),
            Direction::Column => (y, x),
        }
    }
    pub(super) fn movement_axis(self, dx: i16, dy: i16) -> i16 {
        self.axes(dx, dy).0
    }
    pub(super) fn insets(self) -> (u16, u16) {
        (self.padding, self.gap)
    }
    pub(super) fn point(self) -> (u16, u16) {
        (self.x, self.y)
    }
    pub(super) fn child_origin(self, nodes: &[Node], id: u16) -> Option<(u16, u16)> {
        // At most eight fixed-size slots, proven in bounds once at parse.
        // Moving the whole frame and reordering children preserve that proof.
        let mut step = self.padding;
        for n in nodes {
            if n.id == id {
                return Some(match self.direction {
                    Direction::Row => (self.x + step, self.y + self.padding),
                    Direction::Column => (self.x + self.padding, self.y + step),
                });
            }
            step += self.axes(n.width, n.height).0 + self.gap;
        }
        None
    }
}
