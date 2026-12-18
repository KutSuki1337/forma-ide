//! Version 3 has its own strict reader/writer. The version 1/2 codecs and the
//! frozen HTML template do not use any of these types.
use super::super::{
    read_kind, Canvas, Direction, Error, Kind, Node, Object, FORMAT, HEIGHT, WIDTH,
};
use super::{Layout, OuterItem, StackStyle, State, MAX_INNER, MAX_OUTER, VERSION};
use serde::de::{Error as _, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::{fmt, marker::PhantomData};

struct Limited<T, const N: usize>(Vec<T>);
impl<'de, T: Deserialize<'de>, const N: usize> Deserialize<'de> for Limited<T, N> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct List<T, const N: usize>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for List<T, N> {
            type Value = Limited<T, N>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "at most {N} ordered stack children")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(N);
                for _ in 0..N {
                    let Some(child) = seq.next_element()? else {
                        return Ok(Limited(out));
                    };
                    out.push(child);
                }
                if seq.next_element::<IgnoredAny>()?.is_some() {
                    return Err(A::Error::invalid_length(N + 1, &self));
                }
                Ok(Limited(out))
            }
        }
        d.deserialize_seq(List::<T, N>(PhantomData))
    }
}

fn direction<'de, D: Deserializer<'de>>(d: D) -> Result<Direction, D::Error> {
    match String::deserialize(d)?.as_str() {
        "row" => Ok(Direction::Row),
        "column" => Ok(Direction::Column),
        _ => Err(D::Error::custom("unsupported stack direction")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    format: String,
    version: u32,
    canvas: Object<Canvas>,
    stack: Object<Root>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Root {
    id: u16,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    #[serde(deserialize_with = "direction")]
    direction: Direction,
    padding: u16,
    gap: u16,
    children: Limited<Object<OuterWire>, MAX_OUTER>,
}

// Keep the first map typed and streaming even when `kind` is last. A seen
// optional key cannot carry null; that makes role-incompatible fields fail
// closed instead of being silently interpreted as absent.
struct Field<T>(Option<T>);
impl<T> Default for Field<T> {
    fn default() -> Self {
        Self(None)
    }
}
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Field<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(Some(T::deserialize(d)?)))
    }
}

struct Axis(Direction);
impl<'de> Deserialize<'de> for Axis {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        direction(d).map(Self)
    }
}

#[derive(Clone, Copy)]
enum OuterKind {
    Label,
    Button,
    Stack,
}
impl<'de> Deserialize<'de> for OuterKind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match String::deserialize(d)?.as_str() {
            "label" => Ok(Self::Label),
            "button" => Ok(Self::Button),
            "stack" => Ok(Self::Stack),
            _ => Err(D::Error::custom("unsupported v3 root child")),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OuterWire {
    id: u16,
    kind: OuterKind,
    #[serde(default)]
    width: Field<u16>,
    #[serde(default)]
    height: Field<u16>,
    #[serde(default)]
    text: Field<String>,
    #[serde(default)]
    direction: Field<Axis>,
    #[serde(default)]
    padding: Field<u16>,
    #[serde(default)]
    gap: Field<u16>,
    #[serde(default)]
    children: Field<Limited<Object<LeafWire>, MAX_INNER>>,
}

struct Inner {
    id: u16,
    direction: Direction,
    padding: u16,
    gap: u16,
    children: Limited<Object<LeafWire>, MAX_INNER>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LeafWire {
    id: u16,
    #[serde(deserialize_with = "read_kind")]
    kind: Kind,
    width: u16,
    height: u16,
    text: String,
}
impl LeafWire {
    fn leaf(self) -> Node {
        Node {
            id: self.id,
            kind: self.kind,
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
            text: self.text,
        }
    }
}

impl OuterWire {
    fn leaf(self) -> Result<Node, Error> {
        if self.direction.0.is_some()
            || self.padding.0.is_some()
            || self.gap.0.is_some()
            || self.children.0.is_some()
        {
            return Err(Error::Wire);
        }
        Ok(LeafWire {
            id: self.id,
            kind: match self.kind {
                OuterKind::Label => Kind::Label,
                OuterKind::Button => Kind::Button,
                OuterKind::Stack => return Err(Error::Wire),
            },
            width: self.width.0.ok_or(Error::Wire)?,
            height: self.height.0.ok_or(Error::Wire)?,
            text: self.text.0.ok_or(Error::Wire)?,
        }
        .leaf())
    }
    fn group(self) -> Result<Inner, Error> {
        if self.width.0.is_some() || self.height.0.is_some() || self.text.0.is_some() {
            return Err(Error::Wire);
        }
        Ok(Inner {
            id: self.id,
            direction: self.direction.0.ok_or(Error::Wire)?.0,
            padding: self.padding.0.ok_or(Error::Wire)?,
            gap: self.gap.0.ok_or(Error::Wire)?,
            children: self.children.0.ok_or(Error::Wire)?,
        })
    }
}

pub(super) fn parse(text: &str) -> Result<State, Error> {
    let Object(wire) = serde_json::from_str::<Object<Wire>>(text).map_err(|_| Error::Wire)?;
    if wire.format != FORMAT || wire.version != VERSION {
        return Err(Error::Version);
    }
    if wire.canvas.0
        != (Canvas {
            width: WIDTH,
            height: HEIGHT,
        })
    {
        return Err(Error::Bounds);
    }
    let Object(root) = wire.stack;
    let mut outer_items = Vec::with_capacity(root.children.0.len());
    let mut group = None;
    for Object(child) in root.children.0 {
        let item = match child.kind {
            OuterKind::Label | OuterKind::Button => OuterItem::Leaf(child.leaf()?),
            OuterKind::Stack => {
                if group.is_some() {
                    return Err(Error::Bounds);
                }
                group = Some(child.group()?);
                OuterItem::Group
            }
        };
        outer_items.push(item);
    }
    let inner = group.ok_or(Error::Bounds)?;
    let inner_items = inner
        .children
        .0
        .into_iter()
        .map(|Object(item)| item.leaf())
        .collect();
    State::new(
        Layout {
            root: StackStyle {
                id: root.id,
                padding: root.padding,
                gap: root.gap,
            },
            root_size: (root.width, root.height),
            root_axis: root.direction,
            inner: StackStyle {
                id: inner.id,
                padding: inner.padding,
                gap: inner.gap,
            },
            outer_items,
            inner_items,
        },
        (root.x, root.y),
        inner.direction,
    )
}

#[derive(Serialize)]
struct Output<'a> {
    format: &'static str,
    version: u32,
    canvas: Canvas,
    stack: RootOutput<'a>,
}

#[derive(Serialize)]
struct RootOutput<'a> {
    id: u16,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    direction: Direction,
    padding: u16,
    gap: u16,
    children: Vec<OuterOutput<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum OuterOutput<'a> {
    Leaf(LeafOutput<'a>),
    Inner(InnerOutput<'a>),
}

#[derive(Serialize)]
struct InnerOutput<'a> {
    kind: &'static str,
    id: u16,
    direction: Direction,
    padding: u16,
    gap: u16,
    children: Vec<LeafOutput<'a>>,
}

#[derive(Serialize)]
struct LeafOutput<'a> {
    id: u16,
    kind: Kind,
    width: u16,
    height: u16,
    text: &'a str,
}
impl<'a> From<&'a Node> for LeafOutput<'a> {
    fn from(leaf: &'a Node) -> Self {
        Self {
            id: leaf.id,
            kind: leaf.kind,
            width: leaf.width,
            height: leaf.height,
            text: &leaf.text,
        }
    }
}

pub(super) fn export(state: &State) -> Result<String, Error> {
    let layout = &state.layout;
    let origin = state.current.origin;
    let children = state.current.outer[..layout.outer_items.len()]
        .iter()
        .map(|&idx| match &layout.outer_items[usize::from(idx)] {
            OuterItem::Leaf(leaf) => OuterOutput::Leaf(leaf.into()),
            OuterItem::Group => OuterOutput::Inner(InnerOutput {
                kind: "stack",
                id: layout.inner.id,
                direction: state.current.inner_axis,
                padding: layout.inner.padding,
                gap: layout.inner.gap,
                children: state.current.inner[..layout.inner_items.len()]
                    .iter()
                    .map(|&idx| (&layout.inner_items[usize::from(idx)]).into())
                    .collect(),
            }),
        })
        .collect();
    serde_json::to_string_pretty(&Output {
        format: FORMAT,
        version: VERSION,
        canvas: Canvas {
            width: WIDTH,
            height: HEIGHT,
        },
        stack: RootOutput {
            id: layout.root.id,
            x: origin.0,
            y: origin.1,
            width: layout.root_size.0,
            height: layout.root_size.1,
            direction: layout.root_axis,
            padding: layout.root.padding,
            gap: layout.root.gap,
            children,
        },
    })
    .map_err(|_| Error::Wire)
}
