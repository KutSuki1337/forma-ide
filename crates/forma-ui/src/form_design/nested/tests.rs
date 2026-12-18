use super::super::{Panel, MAX_BYTES};
use super::*;
use serde_json::{json, Value};

fn fixture() -> Value {
    json!({
        "format": "forma-native-form", "version": 3,
        "canvas": {"width":480, "height":320},
        "stack": {"id":10,"x":40,"y":48,"width":320,"height":200,"direction":"row","padding":8,"gap":10,
          "children":[
            {"id":20,"kind":"stack","direction":"column","padding":6,"gap":4,"children":[
              {"id":21,"kind":"button","width":72,"height":24,"text":"Форма 中文 👩‍💻"},
              {"id":22,"kind":"button","width":88,"height":32,"text":"Second"}
            ]},
            {"id":11,"kind":"button","width":66,"height":30,"text":"Peer"}
          ]
        },
    })
}

fn open(v: &Value) -> Panel {
    Panel::parse(&v.to_string()).unwrap()
}

fn bbox(p: &Panel, id: u16) -> ((u16, u16), (u16, u16)) {
    let item = p.nested_items().find(|item| item.id == id).unwrap();
    (item.at, item.size)
}

fn ids(p: &Panel) -> Vec<u16> {
    p.nested_items().map(|item| item.id).collect()
}

#[test]
fn mixed_axis_flip_moves_an_outer_sibling_and_is_one_reversible_edit() {
    let mut p = open(&fixture());
    assert_eq!(bbox(&p, 20), ((48, 56), (100, 72)));
    assert_eq!(bbox(&p, 21), ((54, 62), (72, 24)));
    assert_eq!(bbox(&p, 22), ((54, 90), (88, 32)));
    assert_eq!(bbox(&p, 11), ((158, 56), (66, 30)));
    assert_eq!(p.selection, Some(10));
    assert!(!p.can_flip_inner());
    p.begin_drag((49., 57.));
    assert_eq!(p.selection, Some(20));
    assert!(!p.dragging() && !p.dirty());
    assert!(p.can_flip_inner());
    p.flip_inner();
    assert_eq!(p.nested_axis(), Some(Direction::Row));
    assert_eq!(bbox(&p, 20), ((48, 56), (176, 44)));
    assert_eq!(bbox(&p, 21), ((54, 62), (72, 24)));
    assert_eq!(bbox(&p, 22), ((130, 62), (88, 32)));
    assert_eq!(bbox(&p, 11), ((234, 56), (66, 30)));
    p.undo();
    assert!(!p.can_undo() && p.can_redo() && !p.dirty());
    assert_eq!(bbox(&p, 11).0, (158, 56));
    assert_eq!(bbox(&p, 22).0, (54, 90));
    p.redo();
    assert_eq!(bbox(&p, 11).0, (234, 56));
    assert_eq!(p.selection, Some(20));
    assert!(p.can_undo() && !p.can_redo() && p.dirty());
    let json = p.export().unwrap();
    let mut expected = fixture();
    expected["stack"]["children"][0]["direction"] = "row".into();
    assert_eq!(serde_json::from_str::<Value>(&json).unwrap(), expected);
    let reopened = Panel::parse(&json).unwrap();
    assert!(!reopened.dirty());
    assert_eq!(bbox(&reopened, 22), bbox(&p, 22));
    assert_eq!(bbox(&reopened, 11), bbox(&p, 11));
    assert!(!p.supports_html() && matches!(p.export_html(), Err(Error::Version)));
}

#[test]
fn column_root_uses_inner_height_and_nested_selection_reorders_only_its_owner() {
    let mut value = fixture();
    value["stack"]["direction"] = "column".into();
    value["stack"]["children"][0]["direction"] = "row".into();
    let mut p = open(&value);
    assert_eq!(bbox(&p, 11).0, (48, 110));
    p.begin_drag((49., 57.));
    p.flip_inner();
    assert_eq!(bbox(&p, 11).0, (48, 138));
    assert_eq!(bbox(&p, 22).0, (54, 90));
    p.undo();
    assert_eq!(bbox(&p, 11).0, (48, 110));
    p.begin_drag((140., 72.));
    assert_eq!(p.selection, Some(22)); // deeper than the group and the root.
    assert!(!p.dragging());
    p.nudge(0, -8); // wrong axis cannot consume the valid redo.
    assert!(!p.can_undo() && p.can_redo());
    p.nudge(-8, 0); // Shift still swaps only one sibling.
    assert_eq!(ids(&p), [10, 20, 22, 21, 11]);
    assert_eq!(bbox(&p, 22).0, (54, 62));
    assert_eq!(bbox(&p, 21).0, (146, 62));
    assert_eq!(bbox(&p, 11).0, (48, 110));
    p.begin_drag((49., 57.));
    p.nudge(0, 1);
    assert_eq!(ids(&p), [10, 11, 20, 22, 21]);
    assert_eq!(bbox(&p, 11).0, (48, 56));
    assert_eq!(bbox(&p, 20).0, (48, 96));
    assert_eq!(bbox(&p, 22).0, (54, 102));
    p.cycle_node(false);
    assert_eq!(p.selection, Some(22));
    p.cycle_node(true);
    assert_eq!(p.selection, Some(20));
    p.undo();
    assert_eq!(ids(&p), [10, 20, 22, 21, 11]);
    p.undo();
    assert_eq!(ids(&p), [10, 20, 21, 22, 11]);
    assert!(!p.dirty());
}

#[test]
fn no_fit_preview_and_root_drag_cancel_do_not_change_baseline_or_overflow() {
    let mut v = fixture();
    v["stack"]["width"] = 200.into(); // column inner fits; flipped row would require 268 px.
    let mut p = open(&v);
    p.begin_drag((49., 57.));
    assert_eq!(p.selection, Some(20));
    assert!(!p.nested_flip_fits() && !p.can_flip_inner());
    p.flip_inner();
    assert!(!p.dirty() && !p.can_undo());
    p.begin_drag((41., 49.));
    p.drag_to((65., 65.));
    assert!(p.dragging());
    assert_eq!(bbox(&p, 10).0, (64, 64));
    assert_eq!(bbox(&p, 22).0, (78, 106));
    assert_eq!(
        bbox(&Panel::parse(&p.export().unwrap()).unwrap(), 10).0,
        (40, 48)
    );
    p.toggle_preview();
    assert!(!p.dragging() && !p.dirty());
    assert_eq!(bbox(&p, 10).0, (40, 48));
    p.begin_drag((41., 49.));
    p.nudge(8, 8);
    assert!(!p.dragging() && !p.dirty());
    p.toggle_preview();
    p.begin_drag((41., 49.));
    p.drag_to((999., 999.));
    p.finish_drag();
    assert_eq!(bbox(&p, 10).0, (280, 120));
    assert_eq!(bbox(&p, 11).0, (398, 128));
    p.undo();
    assert_eq!(bbox(&p, 10).0, (40, 48));
    assert!(!p.can_undo() && !p.dirty() && p.can_redo());
}

#[test]
fn root_move_and_history_reject_stale_noop_or_out_of_bounds_state() {
    let mut n = parse(&fixture().to_string()).unwrap();
    assert!(!n.move_root(20, (40, 48), (41, 48)));
    assert!(!n.move_root(10, (41, 48), (42, 48)));
    assert!(!n.move_root(10, (40, 48), (161, 48)));
    let mut bad = n.current;
    bad.inner[1] = bad.inner[0];
    assert!(!n.apply(n.current, bad));
    assert!(!n.can_undo() && !n.dirty());
    for i in 0..(HISTORY + 4) {
        let at = n.origin();
        assert!(n.move_root(10, at, (41 - (i % 2) as u16, 48)));
    }
    assert_eq!(n.undo.len(), HISTORY);
    for _ in 0..HISTORY {
        assert_eq!(n.undo(), Some(10));
    }
    assert_eq!(n.undo(), None);
    assert_eq!(n.redo.len(), HISTORY);
    assert_eq!(n.origin(), (40, 48));
    assert!(!n.move_root(10, (40, 48), (40, 48)));
    assert_eq!(n.redo.len(), HISTORY);
}

#[test]
fn strict_arity_ids_roles_depth_and_layout_fit_fail_closed() {
    let source = fixture().to_string();
    for (from, to) in [
        ("\"version\":3", "\"version\":2,\"version\":3"),
        ("\"id\":20", "\"id\":20,\"id\":20"),
        (
            "\"kind\":\"stack\"",
            "\"kind\":\"stack\",\"kind\":\"stack\"",
        ),
        ("\"kind\":\"stack\"", "\"kind\":\"stack\",\"width\":100"),
        ("\"kind\":\"stack\"", "\"kind\":\"stack\",\"x\":3"),
        ("\"id\":11", "\"id\":11,\"children\":null"),
        ("\"id\":11", "\"id\":11,\"padding\":6"),
        ("\"id\":21", "\"id\":21,\"children\":[]"),
        ("\"id\":21", "\"id\":21,\"external\":\"fixture\""),
        (
            "\"direction\":\"column\"",
            "\"direction\":{\"column\":null}",
        ),
        ("\"id\":22", "\"id\":20"),
        ("\"id\":11", "\"id\":10"),
        ("\"width\":320", "\"width\":191"),
        ("\"width\":320", "\"width\":441"),
        ("\"gap\":4", "\"gap\":33"),
        ("\"padding\":6", "\"padding\":3"),
        ("\"text\":\"Second\"", "\"text\":\"raw\\u0000control\""),
    ] {
        assert!(source.contains(from));
        assert!(
            Panel::parse(&source.replacen(from, to, 1)).is_err(),
            "accepted malformed {from}"
        );
    }
    let mut v = fixture();
    v["stack"]["children"][0]["children"][1] =
        json!({ "id":22,"kind":"stack","direction":"row","padding":4,"gap":0,"children":[] });
    assert!(Panel::parse(&v.to_string()).is_err());
    v = fixture();
    v["stack"]["children"][0]["children"] =
        json!([[21, "button", 72, 24, "sequence instead of object"]]);
    assert!(Panel::parse(&v.to_string()).is_err());
    v = fixture();
    let inner = v["stack"]["children"][0]["children"]
        .as_array_mut()
        .unwrap();
    inner.pop();
    assert!(Panel::parse(&v.to_string()).is_err());
    v = fixture();
    let root = v["stack"]["children"].as_array_mut().unwrap();
    root.remove(0);
    assert!(Panel::parse(&v.to_string()).is_err());
    assert!(matches!(
        Panel::parse(&format!("{}{}", " ".repeat(MAX_BYTES), source)),
        Err(Error::Size)
    ));
}

#[test]
fn maximum_bounded_projection_first_and_last_positions_and_v2_html_isolation() {
    let mut v = fixture();
    v["stack"]["children"][0]["children"] = (21..25)
        .map(|id| json!({"id":id,"kind":"button","width":32,"height":20,"text":"灯".repeat(120)}))
        .collect::<Vec<_>>()
        .into();
    v["stack"]["children"].as_array_mut().unwrap().extend(
        (12..14).map(|id| json!({"id":id,"kind":"label","width":32,"height":20,"text":"Fixture"})),
    );
    let mut p = open(&v);
    assert_eq!(ids(&p), [10, 20, 21, 22, 23, 24, 11, 12, 13]);
    p.cycle_node(true);
    assert_eq!(p.selection, Some(13));
    p.cycle_node(false);
    assert_eq!(p.selection, Some(10));
    assert_eq!(
        serde_json::from_str::<Value>(&p.export().unwrap()).unwrap(),
        v
    );
    assert!(!p.supports_html());
    let v2 = r#"{"format":"forma-native-form","version":2,"canvas":{"width":480,"height":320},"stack":{"id":10,"x":40,"y":48,"width":320,"height":200,"direction":"row","padding":8,"gap":10,"children":[{"id":11,"kind":"button","width":66,"height":30,"text":"Peer"}]}}"#;
    let old = Panel::parse(v2).unwrap();
    assert_eq!(old.nested_axis(), None);
    assert!(old.supports_html() && old.export_html().unwrap().contains("native-form-v2-html-1"));
    let root = v["stack"]["children"].as_array_mut().unwrap();
    root.push(json!({"id":14,"kind":"label","width":32,"height":20,"text":"Too many"}));
    assert!(matches!(Panel::parse(&v.to_string()), Err(Error::Wire)));
}
