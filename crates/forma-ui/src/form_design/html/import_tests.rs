use super::super::Panel;
use super::{import_generated_html, HtmlImportError, MAX_BYTES};
use forma_text::Document;
use serde_json::{json, Value};

const CAPTION: &str = "  中文 👩‍💻 é &lt; &amp; <em title='literal'>&</em> \"text\"  ";

fn form(axis: &str) -> Value {
    json!({
        "format": "forma-native-form", "version": 2,
        "canvas": {"width": 480, "height": 320},
        "stack": {"id": 10, "x": 40, "y": 48, "width": 240, "height": 130,
                  "direction": axis, "padding": 8, "gap": 6,
            "children": [
                {"id": 11, "kind": "label", "width": 60, "height": 24, "text": CAPTION},
                {"id": 12, "kind": "button", "width": 96, "height": 36, "text": "Inert"},
            ]
        },
    })
}

fn html_for(form: &Value) -> String {
    Panel::parse(&form.to_string())
        .unwrap()
        .export_html()
        .unwrap()
}

fn assert_exact(form: &Value) {
    let html = html_for(form);
    let json = import_generated_html(html.as_bytes()).unwrap();
    assert_eq!(&serde_json::from_str::<Value>(&json).unwrap(), form);
    assert_eq!(Panel::parse(&json).unwrap().export_html().unwrap(), html);
}

#[test]
fn exact_row_and_column_v2_restore_bounds_order_unicode_and_one_entity_layer() {
    assert_exact(&form("row"));
    let mut col = form("column");
    col["stack"]["x"] = 0.into();
    col["stack"]["children"].as_array_mut().unwrap().reverse();
    col["stack"]["children"][0]["text"] = "".into();
    assert_exact(&col);
    let html = html_for(&form("row"));
    assert!(html.contains("&amp;lt; &amp;amp; &lt;em title=&#39;literal&#39;&gt;"));
    // Membership in the canonical format, not a proof of file provenance.
    let typed_edit = html.replace("left:40px;top:", "left:41px;top:");
    let json = import_generated_html(typed_edit.as_bytes()).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&json).unwrap()["stack"]["x"],
        41
    );
    assert_eq!(
        Panel::parse(&json).unwrap().export_html().unwrap(),
        typed_edit
    );
}

#[test]
fn cap_and_pinned_grammar_reject_noncanonical_source_bytes_without_normalizing() {
    let html = html_for(&form("row"));
    let crlf = html.replace('\n', "\r\n");
    let mixed = html.replacen("</head>\n", "</head>\r\n", 1);
    for different in [&crlf, &mixed] {
        let doc = Document::from_bytes(different.as_bytes()).unwrap();
        assert_eq!(doc.text(), html);
        assert_eq!(doc.to_bytes().unwrap(), different.as_bytes());
        assert_eq!(
            import_generated_html(&doc.to_bytes().unwrap()),
            Err(HtmlImportError::Template)
        );
    }
    let bom = [b"\xef\xbb\xbf".as_slice(), html.as_bytes()].concat();
    assert_eq!(import_generated_html(&bom), Err(HtmlImportError::Encoding));
    let mut corrupt = html.into_bytes();
    corrupt.push(0xff);
    assert_eq!(
        import_generated_html(&corrupt),
        Err(HtmlImportError::Encoding)
    );
    assert_eq!(
        import_generated_html(&vec![b' '; MAX_BYTES + 1]),
        Err(HtmlImportError::Size)
    );
    assert_eq!(import_generated_html(b""), Err(HtmlImportError::Template));
    assert_eq!(
        import_generated_html(b"<html><body>another document</body></html>"),
        Err(HtmlImportError::Template)
    );
}

#[test]
fn rejects_modified_scaffold_unknown_vocabulary_and_noncanonical_numeric_spelling() {
    let html = html_for(&form("row"));
    for (from, to) in [
        ("native-form-v2-html-1", "native-form-v2-html-2"),
        ("default-src 'none';", "default-src 'self';"),
        ("margin:0;padding:0", "margin:1px;padding:0"),
        (
            "id=\"forma-stack-10\"",
            "id=\"forma-stack-10\" data-extra=\"fixture\"",
        ),
        (
            "id=\"forma-leaf-11\"",
            "id=\"forma-leaf-11\" id=\"second-id\"",
        ),
        ("class=\"leaf label\"", "class=\"leaf decorative\""),
        (
            "<span dir=\"auto\">",
            "<span dir=\"auto\"><i>embedded text</i>",
        ),
        (
            "flex-direction:row;padding:",
            "flex-direction:row-reverse;padding:",
        ),
        ("left:40px;", "left:040px;"),
        ("left:40px;", "left:+40px;"),
        ("left:40px;", "left:-1px;"),
        ("left:40px;", "left:4.0px;"),
        ("left:40px;", "left:65536px;"),
        ("left:40px;", "left:123456px;"),
        ("left:40px;", "left:40em;"),
        ("&amp;lt;", "&#38;lt;"),
        ("&amp;lt;", "&not-supported;"),
        ("&#39;", "&apos;"),
        ("&quot;text&quot;", "\"text\""),
        ("</main>\n", "</main>\n<footer>ordinary HTML</footer>\n"),
        ("</html>\n", "</html>\n\n"),
    ] {
        assert!(html.contains(from));
        let different = html.replacen(from, to, 1);
        assert_eq!(
            import_generated_html(different.as_bytes()),
            Err(HtmlImportError::Template),
            "unexpected acceptance of changed template field {from:?}",
        );
    }
}

#[test]
fn existing_v2_typed_validator_rejects_invalid_semantics_of_canonical_tokens() {
    let html = html_for(&form("row"));
    for (from, to) in [
        ("forma-stack-10", "forma-stack-0"),
        ("forma-leaf-11", "forma-leaf-10"),
        ("forma-leaf-11", "forma-leaf-12"),
        ("left:40px;", "left:300px;"),
        ("padding:8px;", "padding:3px;"),
        ("gap:6px", "gap:33px"),
        ("width:60px;height:24px", "width:200px;height:24px"),
        ("width:96px;height:36px", "width:96px;height:120px"),
        ("Inert</span>", "\u{202e}</span>"),
        ("Inert</span>", "control\0</span>"),
    ] {
        assert!(html.contains(from));
        assert_eq!(
            import_generated_html(html.replacen(from, to, 1).as_bytes()),
            Err(HtmlImportError::Layout)
        );
    }
    let children_start = html.find("    <div id=\"forma-leaf-").unwrap();
    let children_end = html.find("\n  </div>").unwrap() + 1;
    let zero = format!("{}{}", &html[..children_start], &html[children_end..]);
    assert_eq!(
        import_generated_html(zero.as_bytes()),
        Err(HtmlImportError::Layout)
    );
    let repeated = format!(
        "{}{}{}",
        &html[..children_start],
        html[children_start..children_end].repeat(5),
        &html[children_end..]
    );
    assert_eq!(
        import_generated_html(repeated.as_bytes()),
        Err(HtmlImportError::Layout)
    );
    let excessive = html.replace("Inert</span>", &format!("{}</span>", "x".repeat(121)));
    assert_eq!(
        import_generated_html(excessive.as_bytes()),
        Err(HtmlImportError::Layout)
    );
}

#[test]
fn largest_literal_captions_and_all_eight_children_round_trip_as_v2_json() {
    let mut maximum = form("row");
    maximum["stack"]["width"] = 440.into();
    let children: Vec<_> = (0..8)
        .map(|i| {
            json!({"id":65528+i, "kind":"label", "width":32, "height":20,
                        "text": if i % 2 == 0 { "\"".repeat(120) } else { "💡".repeat(120) }})
        })
        .collect();
    maximum["stack"]["children"] = children.into();
    assert!(html_for(&maximum).len() <= MAX_BYTES);
    assert_exact(&maximum);
}
