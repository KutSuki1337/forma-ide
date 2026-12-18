use super::*;

const CAPTION: &str = "  中文 👩‍💻 </span><em data-example='&'>literal</em> &amp; \"quoted\"  ";

fn form(direction: &str) -> serde_json::Value {
    serde_json::json!({
        "format": "forma-native-form", "version": 2,
        "canvas": {"width": 480, "height": 320},
        "stack": {"id": 10, "x": 40, "y": 48, "width": 240, "height": 130,
                  "direction": direction, "padding": 8, "gap": 6,
            "children": [
                {"id": 11, "kind": "label", "width": 60, "height": 24, "text": CAPTION},
                {"id": 12, "kind": "button", "width": 96, "height": 36, "text": "Inert"},
            ]
        },
    })
}

#[test]
fn emits_only_validated_named_layout_fields_and_one_layer_of_text_escapes() {
    let row = Panel::parse(&form("row").to_string()).unwrap();
    let col = Panel::parse(&form("column").to_string()).unwrap();
    let html = row.export_html().unwrap();
    assert!(html.starts_with("<!doctype html>\n"));
    assert!(html.contains("data-forma-export=\"native-form-v2-html-1\""));
    assert!(html.contains("default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"));
    assert!(html.contains("width:480px;height:320px"));
    assert!(html.contains("id=\"forma-stack-10\" class=\"stack\" style=\"left:40px;top:48px;width:240px;height:130px;flex-direction:row;padding:8px;gap:6px\""));
    assert!(
        html.contains("id=\"forma-leaf-11\" class=\"leaf label\" style=\"width:60px;height:24px\"")
    );
    assert!(html.contains(
        "id=\"forma-leaf-12\" class=\"leaf button-look\" style=\"width:96px;height:36px\""
    ));
    assert!(html.contains("<span dir=\"auto\">  中文 👩‍💻 &lt;/span&gt;&lt;em data-example=&#39;&amp;&#39;&gt;literal&lt;/em&gt; &amp;amp; &quot;quoted&quot;  </span>"));
    for tag in [
        "<script",
        "<em ",
        "<a ",
        "<form ",
        "<button",
        "<link ",
        "<iframe",
        "@font-face",
        "url(",
    ] {
        assert!(!html.contains(tag), "nonvisual tag or style: {tag}");
    }
    assert!(html.find("id=\"forma-leaf-11\"") < html.find("id=\"forma-leaf-12\""));
    assert_eq!(
        col.export_html().unwrap(),
        html.replace("flex-direction:row", "flex-direction:column")
    );
    assert_eq!(row.export_html().unwrap(), html);
    assert_eq!(
        Panel::parse(&row.export().unwrap())
            .unwrap()
            .export_html()
            .unwrap(),
        html
    );
}

#[test]
fn captures_committed_v2_order_and_geometry_without_touching_layout_history() {
    let mut panel = Panel::parse(&form("row").to_string()).unwrap();
    let start = panel.export_html().unwrap();
    panel.begin_drag((122., 62.)); // select leaf 12 (never a free drag).
    panel.nudge(-1, 0);
    let reordered = panel.export_html().unwrap();
    assert!(reordered.find("id=\"forma-leaf-12\"") < reordered.find("id=\"forma-leaf-11\""));
    assert_eq!(panel.selection, Some(12));
    panel.begin_drag((42., 50.));
    panel.drag_to((66., 66.));
    assert!(panel.dragging());
    assert_eq!(panel.displayed_stack().unwrap().point(), (64, 64));
    assert_eq!(panel.export_html().unwrap(), reordered);
    assert!(panel.dragging() && panel.dirty() && panel.can_undo() && !panel.can_redo());
    panel.finish_drag();
    let moved = panel.export_html().unwrap();
    assert!(moved.contains("left:64px;top:64px"));
    let json = panel.export().unwrap();
    panel.toggle_preview();
    assert_eq!(panel.export_html().unwrap(), moved);
    assert_eq!(panel.export().unwrap(), json);
    assert!(panel.preview && panel.dirty() && panel.can_undo());
    assert_eq!(panel.selection, Some(10));
    panel.undo();
    assert_eq!(panel.export_html().unwrap(), reordered);
    panel.undo();
    assert_eq!(panel.export_html().unwrap(), start);
    assert!(!panel.dirty() && !panel.can_undo() && panel.can_redo());
    panel.redo();
    panel.redo();
    assert_eq!(panel.export_html().unwrap(), moved);
}

#[test]
fn maximum_v2_caption_expansion_fits_and_v1_is_not_html_eligible() {
    let mut full = form("row");
    full["stack"]["width"] = 400.into();
    full["stack"]["children"] = (1..=8)
        .map(|id| serde_json::json!({"id": id, "kind": "label", "width": 32, "height": 20, "text": "\"".repeat(120)}))
        .collect::<Vec<_>>()
        .into();
    let full = Panel::parse(&full.to_string()).unwrap();
    let html = full.export_html().unwrap();
    assert!(full.supports_html());
    assert!(html.len() <= html::MAX_BYTES);
    assert_eq!(html.matches("id=\"forma-leaf-").count(), 8);
    assert_eq!(html.matches("&quot;").count(), 8 * 120);
    let v1 = Panel::parse(
        r#"{"format":"forma-native-form","version":1,"canvas":{"width":480,"height":320},"components":[]}"#,
    )
    .unwrap();
    assert!(!v1.supports_html());
    assert!(matches!(v1.export_html(), Err(Error::Version)));
    assert!(Panel::parse(&v1.export().unwrap()).is_ok());
}

#[test]
fn fifth_tool_stays_in_its_lane_without_shifting_normal_width_v1_tools() {
    for (w, h) in [(280., 200.), (490., 410.), (1180., 740.)] {
        let g = Geometry::new(Rect::new(0., 0., w, h));
        let tools = g.html_tools();
        assert!(tools
            .iter()
            .all(|r| r.right() <= g.panel.right() && !r.intersects(g.board)));
        assert!(tools.windows(2).all(|pair| pair[0].right() < pair[1].x));
        if w == 1180. {
            assert_eq!(tools[..4], g.tools);
        }
        assert_eq!(g.tools[0].w, ((g.panel.w - 24. - 18.) / 4.).clamp(1., 124.));
    }
}
