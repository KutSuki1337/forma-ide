use super::*;

const ROW: &str = r#"{"format":"forma-native-form","version":2,"canvas":{"width":480,"height":320},"stack":{"id":10,"x":40,"y":48,"width":240,"height":130,"direction":"row","padding":8,"gap":6,"children":[{"id":11,"kind":"label","width":60,"height":24,"text":"Форма 中文 👩‍💻"},{"id":12,"kind":"button","width":96,"height":36,"text":"Inert"}]}}"#;

fn pos(p: &Panel, id: u16) -> (u16, u16) {
    p.displayed(p.nodes().iter().find(|n| n.id == id).unwrap())
}
fn order_and_points(p: &Panel) -> Vec<(u16, (u16, u16))> {
    p.nodes().iter().map(|n| (n.id, p.displayed(n))).collect()
}

#[test]
fn row_and_column_reflow_are_exact_and_child_reorder_is_one_history_action() {
    let mut row = Panel::parse(ROW).unwrap();
    let mut col = Panel::parse(&ROW.replace("\"row\"", "\"column\"")).unwrap();
    assert_eq!(order_and_points(&row), [(11, (48, 56)), (12, (114, 56))]);
    assert_eq!(order_and_points(&col), [(11, (48, 56)), (12, (48, 86))]);
    assert_eq!(row.selection, Some(10));
    row.begin_drag((123., 65.));
    row.drag_to((200., 150.));
    row.finish_drag();
    assert_eq!(row.selection, Some(12));
    assert_eq!(pos(&row, 12), (114, 56));
    assert!(!row.can_undo()); // selecting a leaf never grants free drag.
    row.nudge(0, -8); // orthogonal axis is inert.
    assert!(!row.can_undo());
    row.nudge(-8, 0); // Shift still reorders only one slot.
    assert_eq!(order_and_points(&row), [(12, (48, 56)), (11, (150, 56))]);
    assert!(row.dirty());
    row.undo();
    assert_eq!(order_and_points(&row), [(11, (48, 56)), (12, (114, 56))]);
    assert!(!row.dirty() && !row.can_undo() && row.can_redo());
    row.nudge(1, 0); // far edge of the current order: no-op keeps redo.
    assert!(row.can_redo());
    row.redo();
    assert_eq!(pos(&row, 12), (48, 56));
    col.begin_drag((54., 94.));
    assert_eq!(col.selection, Some(12));
    col.nudge(-1, 0);
    assert!(!col.can_undo());
    col.nudge(0, -1);
    assert_eq!(order_and_points(&col), [(12, (48, 56)), (11, (48, 98))]);
    col.undo();
    assert_eq!(pos(&col, 12), (48, 86));
    assert!(!col.dirty());
}

#[test]
fn pad_drag_moves_all_children_but_export_is_only_committed_pos_and_order() {
    let mut p = Panel::parse(ROW).unwrap();
    p.begin_drag((120., 70.)); // button.
    p.nudge(-1, 0);
    p.begin_drag((42., 50.)); // root padding.
    p.drag_to((66., 66.));
    assert_eq!(p.displayed_stack().unwrap().point(), (64, 64));
    assert_eq!(pos(&p, 12), (72, 72));
    let pending = Panel::parse(&p.export().unwrap()).unwrap();
    assert_eq!(pos(&pending, 12), (48, 56));
    assert!(p.cancel_drag());
    assert_eq!(pos(&p, 12), (48, 56));
    p.begin_drag((42., 50.));
    p.drag_to((66., 66.));
    p.finish_drag();
    assert_eq!(pos(&p, 12), (72, 72));
    let out = p.export().unwrap();
    let external: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(external["version"], 2);
    assert!(external.get("components").is_none());
    assert_eq!(
        (
            external["stack"]["x"].as_u64(),
            external["stack"]["y"].as_u64()
        ),
        (Some(64), Some(64))
    );
    assert_eq!(external["stack"]["children"][0]["id"], 12);
    assert!(external["stack"]["children"][0].get("x").is_none());
    assert_eq!(
        order_and_points(&Panel::parse(&out).unwrap()),
        order_and_points(&p)
    );
    p.undo();
    assert_eq!(pos(&p, 12), (48, 56));
    p.undo();
    assert_eq!(pos(&p, 12), (114, 56));
    assert!(!p.dirty());
    p.redo();
    p.redo();
    assert_eq!(pos(&p, 12), (72, 72));
}

#[test]
fn preview_stale_commands_bounds_and_cancel_preserve_layout() {
    let mut p = Panel::parse(ROW).unwrap();
    p.begin_drag((41., 49.));
    p.drag_to((-999., -999.));
    assert_eq!(p.displayed_stack().unwrap().point(), (0, 0));
    p.toggle_preview(); // enter passive preview: discard transient drag.
    assert_eq!(p.displayed_stack().unwrap().point(), (40, 48));
    let before = order_and_points(&p);
    p.begin_drag((120., 60.));
    p.nudge(-8, 0);
    assert_eq!(order_and_points(&p), before);
    assert!(!p.dirty() && !p.can_undo());
    p.toggle_preview();
    assert!(!p.apply(
        Edit::Reorder {
            id: 12,
            other: 65535,
            before: 1,
            after: 0
        },
        true
    ));
    assert!(!p.apply(
        Edit::Move(Move {
            id: 10,
            before: (0, 0),
            after: (56, 57)
        }),
        true
    ));
    assert_eq!(order_and_points(&p), before);
    p.begin_drag((41., 49.));
    p.drag_to((999., 999.));
    p.finish_drag();
    assert_eq!(p.displayed_stack().unwrap().point(), (240, 190));
    assert_eq!(pos(&p, 12), (314, 198));
    p.cycle_node(false);
    assert_eq!(p.selection, Some(11));
    p.cycle_node(true);
    assert_eq!(p.selection, Some(10));
}

#[test]
fn v2_wire_has_no_duplicates_extra_child_coordinates_nested_stack_or_unfittable_children() {
    for (from, to) in [
        (r#""version":2"#, r#""version":1,"version":2"#),
        (r#""padding":8"#, r#""padding":8,"padding":8"#),
        (r#""width":96"#, r#""width":100,"width":96"#),
        (r#""id":11"#, r#""id":11,"x":0"#),
        (r#""id":11"#, r#""id":11,"onClick":"not executable""#),
        (r#""kind":"button"#, r#""kind":"stack","children":[]"#),
        (r#""direction":"row"#, r#""direction":{"row":null}"#),
        (r#""direction":"row"#, r#""direction":"grid""#),
        (r#""version":2"#, r#""version":1"#),
    ] {
        assert!(ROW.contains(from));
        assert!(
            matches!(Panel::parse(&ROW.replace(from, to)), Err(Error::Wire)),
            "{from}"
        );
    }
    for (from, to) in [
        ("\"id\":12", "\"id\":10"),
        ("\"id\":12", "\"id\":11"),
        ("\"width\":60", "\"width\":200"),
        ("\"height\":36", "\"height\":120"),
        ("\"x\":40", "\"x\":300"),
        ("\"padding\":8", "\"padding\":3"),
        ("\"gap\":6", "\"gap\":65535"),
        ("\"gap\":6", "\"gap\":33"),
    ] {
        assert!(
            matches!(Panel::parse(&ROW.replace(from, to)), Err(Error::Bounds)),
            "{from}"
        );
    }
    let mut v: serde_json::Value = serde_json::from_str(ROW).unwrap();
    let template = v["stack"]["children"][0].clone();
    for count in [0, 9] {
        v["stack"]["children"] = (0..count)
            .map(|id| {
                let mut item = template.clone();
                item["id"] = (11 + id).into();
                item
            })
            .collect::<Vec<_>>()
            .into();
        assert!(matches!(Panel::parse(&v.to_string()), Err(Error::Bounds)));
    }
    v["stack"]["children"] = serde_json::json!([[11, "label", 60, 24, "bad array"]]);
    assert!(matches!(Panel::parse(&v.to_string()), Err(Error::Wire)));
    assert!(matches!(
        Panel::parse(&format!("{}{}", " ".repeat(MAX_BYTES), ROW)),
        Err(Error::Size)
    ));
}
