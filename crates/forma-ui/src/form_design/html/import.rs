//! The inverse of one frozen Forma export grammar, not an HTML or CSS parser.
//! All dynamic fields are bounded typed values, and the complete accepted byte
//! stream must be reproduced by the current v2 renderer before returning data.
use super::super::{stack, Canvas, Direction, Kind, Panel, FORMAT, HEIGHT, WIDTH};
use super::{END, HEAD, MAX_BYTES};
use serde::Serialize;

// Limits of this particular HTML export version. The Forma v2 validator also
// checks child count and the full decoded caption, IDs, and aggregate geometry.
const LEAVES: usize = 8;
const CAPTION_SCALARS: usize = 120;
const MAX_ESCAPED_CAPTION_BYTES: usize = 6 * CAPTION_SCALARS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HtmlImportError {
    Size,
    Encoding,
    Template,
    Layout,
}
use HtmlImportError::{Encoding, Layout, Size, Template};

#[derive(Serialize)]
struct Candidate {
    format: &'static str,
    version: u32,
    canvas: Canvas,
    stack: StackFields,
}

#[derive(Serialize)]
struct StackFields {
    id: u16,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    direction: Direction,
    padding: u16,
    gap: u16,
    children: Vec<LeafFields>,
}

#[derive(Serialize)]
struct LeafFields {
    id: u16,
    kind: Kind,
    width: u16,
    height: u16,
    text: String,
}

pub(crate) fn import_generated_html(input: &[u8]) -> Result<String, HtmlImportError> {
    if input.len() > MAX_BYTES {
        return Err(Size);
    }
    if input.starts_with(b"\xef\xbb\xbf") {
        return Err(Encoding);
    }
    let source = std::str::from_utf8(input).map_err(|_| Encoding)?;
    let body = source
        .strip_prefix(HEAD)
        .and_then(|b| b.strip_suffix(END))
        .ok_or(Template)?;
    let stack = Tail(body).stack()?;
    // Construct a DTO from fixed fields, rather than trying to preserve foreign
    // attributes or parse arbitrary embedded JSON supplied by a document.
    let wire = serde_json::to_string(&Candidate {
        format: FORMAT,
        version: stack::VERSION,
        canvas: Canvas {
            width: WIDTH,
            height: HEIGHT,
        },
        stack,
    })
    .map_err(|_| Layout)?;
    let panel = Panel::parse(&wire).map_err(|_| Layout)?;
    let exact = panel.export_html().map_err(|_| Layout)?;
    if exact.as_bytes() != input {
        return Err(Template);
    }
    panel.export().map_err(|_| Layout)
}

struct Tail<'a>(&'a str);
impl Tail<'_> {
    fn take(&mut self, literal: &str) -> bool {
        if let Some(after) = self.0.strip_prefix(literal) {
            self.0 = after;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, literal: &str) -> Result<(), HtmlImportError> {
        if self.take(literal) {
            Ok(())
        } else {
            Err(Template)
        }
    }

    fn number_before(&mut self, literal: &str) -> Result<u16, HtmlImportError> {
        let count = self
            .0
            .bytes()
            .take(6)
            .take_while(u8::is_ascii_digit)
            .count();
        if count == 0 || count > 5 || (count > 1 && self.0.starts_with('0')) {
            return Err(Template);
        }
        let (digits, rest) = self.0.split_at(count);
        let value = digits.parse::<u16>().map_err(|_| Template)?;
        self.0 = rest;
        self.expect(literal)?;
        Ok(value)
    }

    fn stack(mut self) -> Result<StackFields, HtmlImportError> {
        self.expect("  <div id=\"forma-stack-")?;
        let id = self.number_before("\" class=\"stack\" style=\"left:")?;
        let x = self.number_before("px;top:")?;
        let y = self.number_before("px;width:")?;
        let width = self.number_before("px;height:")?;
        let height = self.number_before("px;flex-direction:")?;
        let direction = if self.take("row;padding:") {
            Direction::Row
        } else if self.take("column;padding:") {
            Direction::Column
        } else {
            return Err(Template);
        };
        let padding = self.number_before("px;gap:")?;
        let gap = self.number_before("px\">\n")?;
        let mut children = Vec::with_capacity(LEAVES);
        while !self.0.is_empty() {
            if children.len() == LEAVES {
                return Err(Layout);
            }
            children.push(self.leaf()?);
        }
        Ok(StackFields {
            id,
            x,
            y,
            width,
            height,
            direction,
            padding,
            gap,
            children,
        })
    }

    fn leaf(&mut self) -> Result<LeafFields, HtmlImportError> {
        self.expect("    <div id=\"forma-leaf-")?;
        let id = self.number_before("\" class=\"leaf ")?;
        let kind = if self.take("label\" style=\"width:") {
            Kind::Label
        } else if self.take("button-look\" style=\"width:") {
            Kind::Button
        } else {
            return Err(Template);
        };
        let width = self.number_before("px;height:")?;
        let height = self.number_before("px\"><span dir=\"auto\">")?;
        let (escaped, rest) = self.0.split_at(self.0.find('<').ok_or(Template)?);
        self.0 = rest;
        self.expect("</span></div>\n")?;
        let text = caption(escaped)?;
        Ok(LeafFields {
            id,
            kind,
            width,
            height,
            text,
        })
    }
}

fn caption(mut raw: &str) -> Result<String, HtmlImportError> {
    if raw.len() > MAX_ESCAPED_CAPTION_BYTES {
        return Err(Layout);
    }
    let mut decoded = String::new();
    let mut scalars = 0;
    while let Some(ch) = raw.chars().next() {
        if scalars >= CAPTION_SCALARS {
            return Err(Layout);
        }
        scalars += 1;
        if ch == '&' {
            // Exactly one layer. Literal entity-looking text emitted as
            // &amp;lt; becomes the four characters &lt;, never a tag opener.
            let (after, literal) = [
                ("&amp;", '&'),
                ("&lt;", '<'),
                ("&gt;", '>'),
                ("&quot;", '"'),
                ("&#39;", '\''),
            ]
            .iter()
            .find_map(|&(entity, c)| raw.strip_prefix(entity).map(|after| (after, c)))
            .ok_or(Template)?;
            decoded.push(literal);
            raw = after;
        } else if matches!(ch, '<' | '>' | '"' | '\'') {
            return Err(Template);
        } else {
            decoded.push(ch);
            raw = &raw[ch.len_utf8()..];
        }
    }
    Ok(decoded)
}
