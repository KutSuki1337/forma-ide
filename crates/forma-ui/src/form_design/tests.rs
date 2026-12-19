use super::*;

const SAMPLE: &str = r#"{"format":"forma-native-form","version":1,"canvas":{"width":480,"height":320},"components":[{"id":1,"kind":"label","x":24,"y":28,"width":144,"height":30,"text":"Форма 中文 👩‍💻"},{"id":2,"kind":"button","x":32,"y":42,"width":112,"height":40,"text":"<literal>"}]}"#;

#[test]
fn strict_named_wire_rejects_duplicate_keys_sequences_id_bounds_callbacks_and_controls() {
    let good = Panel::parse(SAMPLE).unwrap();
    let out = good.export().unwrap();
    assert_eq!(Panel::parse(&out).unwrap().nodes(), good.nodes());
    assert_eq!(good.nodes()[0].text, "Форма 中文 👩‍💻");
    for (before, after) in [
        (r#""version":1"#, r#""version":2,"version":1"#),
        (
            r#""width":480,"height":320"#,
            r#""height":100,"width":480,"height":320"#,
        ),
        (r#""id":2"#, r#""id":99,"id":2"#),
        (r#""text":"<literal>"#, r#""text":"before","text":"after"#),
        (r#""kind":"button"#, r#""kind":{"button":null}"#),
        (r#""kind":"button"#, r#""kind":"link"#),
        (r#""x":32"#, r#""x":32.0"#),
        (r#""x":32"#, r#""x":-1"#),
        (r#""x":32"#, r#""x":65536"#),
        (r#"{"width":480,"height":320}"#, "[480,320]"),
        (
            r#""kind":"label"#,
            r#""kind":"label","onClick":"not executable""#,
        ),
        (r#""height":40,"text"#, r#""height":40,"asset":"no","text"#),
        ("<literal>", r"wrong\u202e"),
        ("<literal>", r"wrong\u2028"),
        ("<literal>", r"wrong\n"),
    ] {
        let t = SAMPLE.replace(before, after);
        if t == SAMPLE {
            continue;
        }
        assert!(
            matches!(Panel::parse(&t), Err(Error::Wire | Error::Bounds)),
            "failed for {before}"
        );
    }
    assert!(matches!(
        Panel::parse(r#"["forma-native-form",1,[480,320],[]]"#),
        Err(Error::Wire)
    ));
    assert!(matches!(
        Panel::parse(&SAMPLE.replace("\"version\":1", "\"version\":9")),
        Err(Error::Version)
    ));
    for (from, to) in [
        ("\"id\":2", "\"id\":1"),
        ("\"id\":2", "\"id\":0"),
        ("\"x\":32", "\"x\":400"),
        ("\"height\":40", "\"height\":1"),
        ("\"width\":480", "\"width\":479"),
    ] {
        assert!(matches!(
            Panel::parse(&SAMPLE.replace(from, to)),
            Err(Error::Bounds)
        ));
    }
    assert!(matches!(
        Panel::parse(&format!("{}{}", " ".repeat(MAX_BYTES), SAMPLE)),
        Err(Error::Size)
    ));
    let mut large = serde_json::from_str::<serde_json::Value>(SAMPLE).unwrap();
    let template = large["components"][0].clone();
    let count = (1..=33)
        .map(|id| {
            let mut v = template.clone();
            v["id"] = id.into();
            v
        })
        .collect::<Vec<_>>();
    large["components"] = count.into();
    assert!(matches!(
        Panel::parse(&large.to_string()),
        Err(Error::Bounds)
    ));
}

#[test]
fn drag_frontmost_clamps_and_commits_once_without_touching_underneath() {
    let mut d = Panel::parse(SAMPLE).unwrap();
    d.begin_drag((42., 48.)); // overlaps both, button is the last painted.
    assert_eq!(d.selection, Some(2));
    d.drag_to((150., 120.));
    d.drag_to((1000., 1000.));
    assert_eq!(d.displayed(&d.nodes[1]), (368, 280));
    assert_eq!(d.nodes[1].point(), (32, 42));
    assert!(!d.can_undo() && !d.dirty());
    d.finish_drag();
    assert!(d.can_undo() && d.dirty());
    assert_eq!(d.nodes[0].point(), (24, 28));
    assert_eq!(d.nodes[1].point(), (368, 280));
    d.undo();
    assert_eq!(d.nodes[1].point(), (32, 42));
    assert!(!d.can_undo() && d.can_redo() && !d.dirty());
    d.begin_drag((42., 48.));
    d.drag_to((-90., -100.));
    assert_eq!(d.displayed(&d.nodes[1]), (0, 0));
    assert!(d.cancel_drag());
    assert!(d.can_redo() && !d.dirty());
    d.redo();
    assert_eq!(d.nodes[1].point(), (368, 280));
    d.toggle_preview();
    d.begin_drag((400., 290.));
    d.nudge(-8, -8);
    assert_eq!(d.nodes[1].point(), (368, 280));
    assert!(!d.dragging());
    let copy = Panel::parse(&d.export().unwrap()).unwrap();
    assert_eq!(copy.nodes, d.nodes);
}

#[test]
fn history_is_bounded_and_noops_keep_redo() {
    let mut d = Panel::parse(SAMPLE).unwrap();
    for _ in 0..HISTORY + 20 {
        d.nudge(1, 0);
    }
    assert_eq!(d.undo.len(), HISTORY);
    d.undo();
    d.nudge(0, 0);
    assert!(d.can_redo());
    d.nudge(0, 1);
    assert!(!d.can_redo());
    d.cycle_node(false);
    assert_eq!(d.selection, Some(2));
    d.cycle_node(false);
    assert_eq!(d.selection, Some(1));
}

#[test]
fn logical_layout_projects_onto_same_artboard_at_different_scales_and_sizes() {
    let d = Panel::parse(SAMPLE).unwrap();
    for (w, h) in [(280., 200.), (490., 410.), (1180., 740.)] {
        let g = Geometry::new(Rect::new(0., 0., w, h));
        let n = &d.nodes()[1];
        let r = g.component(n.point(), n);
        assert!(g.board.intersection(r).w > 0. && g.board.intersection(r).h > 0.);
        assert!(!g.tools.iter().any(|tool| tool.intersects(g.board)));
        for scale in [0.75, 1., 1.5, 2., 3.] {
            let phys = r.scaled(scale);
            let q = (phys.x + phys.w * 0.5, phys.y + phys.h * 0.5);
            let p = g.form_point((q.0 / scale, q.1 / scale)).unwrap();
            assert!(
                (p.0 - 88.).abs() < 0.01 && (p.1 - 62.).abs() < 0.01,
                "{p:?}"
            );
        }
    }
}

#[test]
fn starter_is_canonical_v2_and_designable_without_a_path() {
    use crate::model::{Cmd, Model};

    let draft = Model::new_form_starter().unwrap();
    let source = draft.doc.text();
    assert!(draft.path().is_none() && draft.unsaved());
    assert!(draft.doc.saved_bytes().unwrap().is_empty());
    assert_eq!(draft.doc.encoding(), forma_text::Encoding::Utf8);
    assert!(!draft.doc.has_bom());
    assert!(draft.can(Cmd::DesignForm));
    let v: serde_json::Value = serde_json::from_str(&source).unwrap();
    assert_eq!(v["format"], "forma-native-form");
    assert_eq!(v["version"], 2);
    assert_eq!(v["canvas"], serde_json::json!({"width":480,"height":320}));

    let mut panel = Panel::parse(&source).unwrap();
    assert_eq!(panel.export().unwrap(), source);
    assert_eq!(panel.nodes().len(), 2);
    assert_eq!(panel.nodes()[0].text, "Sample label");
    assert_eq!(panel.nodes()[1].text, "Sample button");
    assert_eq!(panel.displayed(&panel.nodes()[1]), (172, 60));
    panel.begin_drag((49., 49.));
    panel.drag_to((73., 65.));
    panel.finish_drag();
    assert_eq!(panel.displayed(&panel.nodes()[1]), (196, 76));
    assert_ne!(panel.export().unwrap(), source);
    assert_eq!(draft.doc.text(), source); // the designer edits its isolated copy.
    panel.undo();
    assert_eq!(panel.export().unwrap(), source);
    assert!(panel.supports_html());
}

#[test]
fn starter_opt_in_stays_with_its_complete_tab_not_preferences_or_matching_text() {
    use crate::{
        model::{Cmd, Model},
        tabs::Tabs,
    };

    let mut ordinary = Model::new();
    let mut tabs = Tabs::new();
    let original = tabs.active();
    let template = starter_json().unwrap();
    ordinary.insert(&template);
    ordinary.select_to(1, false);
    ordinary.select_to(10, true);
    let seeded = Model::new_form_starter().unwrap();
    ordinary.copy_preferences(&seeded);
    assert!(!ordinary.can(Cmd::DesignForm)); // exact same bytes, no opt-in.
    assert!(tabs.add(&mut ordinary, seeded, false));
    let starter = tabs.active();
    assert_ne!(starter, original);
    assert!(ordinary.can(Cmd::DesignForm));
    ordinary.history(true);
    assert!(ordinary.doc.text().is_empty() && !ordinary.unsaved());
    assert!(!ordinary.can(Cmd::DesignForm));

    assert!(tabs.select(&mut ordinary, original));
    assert!(!ordinary.can(Cmd::DesignForm));
    assert_eq!(ordinary.doc.text(), template);
    assert_eq!(ordinary.range(), 1..10);
    assert!(tabs.select(&mut ordinary, starter));
    assert!(!ordinary.can(Cmd::DesignForm));
    ordinary.history(false);
    assert!(ordinary.can(Cmd::DesignForm));
    assert_eq!(ordinary.doc.text(), template);
    assert!(tabs.select(&mut ordinary, original));
    ordinary.history(true);
    assert!(ordinary.doc.text().is_empty() && !ordinary.can(Cmd::DesignForm));
}

#[test]
fn ordinary_fork_after_undo_and_load_do_not_inherit_the_pathless_opt_in() {
    use crate::model::{Cmd, Loaded, Model};
    use forma_text::Document;
    use std::sync::Arc;

    let template = starter_json().unwrap();
    let mut fork = Model::new_form_starter().unwrap();
    fork.history(true);
    fork.insert(&template); // a new user edit can look identical to the starter.
    assert_eq!(fork.doc.text(), template);
    assert!(!fork.can(Cmd::DesignForm));
    fork.history(true);
    fork.history(false);
    assert!(!fork.can(Cmd::DesignForm));

    let mut reloaded = Model::new_form_starter().unwrap();
    reloaded.load(Loaded {
        page: None,
        doc: Document::from_bytes(template.as_bytes()).unwrap(),
        base: Arc::from(template.as_bytes()),
        files: Vec::new(),
        warning: None,
        journal_ok: false,
        recovered: false,
    });
    assert!(reloaded.path().is_none());
    assert_eq!(reloaded.doc.text(), template);
    assert!(!reloaded.can(Cmd::DesignForm));
}

#[test]
fn starter_appends_to_menus_without_moving_existing_form_commands() {
    use crate::model::{Cmd, Menu};

    let view = Menu::View.commands();
    assert_eq!(view[3], Cmd::DesignForm);
    assert_eq!(view[4], Cmd::ImportGeneratedHtml);
    assert_eq!(view.last(), Some(&Cmd::NewFormStarter));
    assert!(Menu::All
        .commands()
        .ends_with(&[Cmd::NewFormStarter, Cmd::RustLocalDefinition]));
    for menu in [Menu::View, Menu::All] {
        let commands = menu.commands();
        assert_eq!(
            commands
                .iter()
                .filter(|&&cmd| cmd == Cmd::NewFormStarter)
                .count(),
            1
        );
    }
}
