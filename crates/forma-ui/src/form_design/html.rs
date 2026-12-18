//! A deterministic visual snapshot of the validated v2 stack. This formatter
//! has no access to the editor, files, browser, asset paths or code execution.
use super::{stack::Stack, Direction, Error, Kind, Node};
use std::fmt::Write;

mod import;
pub(crate) use import::{import_generated_html, HtmlImportError};

pub(super) const MAX_BYTES: usize = 16 * 1024;

const HEAD: &str = r#"<!doctype html>
<html lang="und" data-forma-export="native-form-v2-html-1">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<title>Forma Form Snapshot</title>
<style>
html,body{margin:0;padding:0}
#forma-canvas{position:relative;box-sizing:border-box;width:480px;height:320px;overflow:hidden;background:#1b1c1e;color:#eeeff1;font:14px system-ui,sans-serif;direction:ltr;writing-mode:horizontal-tb}
.stack{position:absolute;box-sizing:border-box;display:flex;flex-wrap:nowrap;align-items:flex-start;justify-content:flex-start;overflow:hidden}
.leaf{box-sizing:border-box;flex:none;min-width:0;min-height:0;display:flex;align-items:center;padding:0 7px;overflow:hidden}
.leaf>span{display:block;min-width:0;overflow:hidden;white-space:pre}
.button-look{background:#f5b942;color:#161719;border-radius:4px}
</style>
</head>
<body>
<main id="forma-canvas" aria-label="Forma visual snapshot">
"#;
const END: &str = "  </div>\n</main>\n</body>\n</html>\n";

pub(super) fn render(frame: Stack, nodes: &[Node]) -> Result<String, Error> {
    let mut html = String::with_capacity(HEAD.len() + END.len() + 1024);
    html.push_str(HEAD);
    let direction = match frame.direction {
        Direction::Row => "row",
        Direction::Column => "column",
    };
    let (padding, gap) = frame.insets();
    // All interpolated attributes/CSS values come from internal enums and
    // unsigned integers, not captions or original JSON spelling.
    writeln!(
        html,
        "  <div id=\"forma-stack-{}\" class=\"stack\" style=\"left:{}px;top:{}px;width:{}px;height:{}px;flex-direction:{direction};padding:{padding}px;gap:{gap}px\">",
        frame.id, frame.x, frame.y, frame.width, frame.height,
    )
    .map_err(|_| Error::Wire)?;
    for n in nodes {
        let kind = match n.kind {
            Kind::Label => "label",
            Kind::Button => "button-look",
        };
        write!(
            html,
            "    <div id=\"forma-leaf-{}\" class=\"leaf {kind}\" style=\"width:{}px;height:{}px\"><span dir=\"auto\">",
            n.id, n.width, n.height,
        )
        .map_err(|_| Error::Wire)?;
        escape_caption(&mut html, &n.text);
        html.push_str("</span></div>\n");
    }
    html.push_str(END);
    if html.len() > MAX_BYTES {
        return Err(Error::Size);
    }
    Ok(html)
}

fn escape_caption(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod import_tests;
