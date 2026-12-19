use super::*;

fn ok(tables: serde_json::Value) -> Vec<u8> {
    format!("{}\n", serde_json::json!({"format":"forma-sqlite-catalog","version":1,"schema":"main","tables":tables})).into_bytes()
}
fn row(n: &str, ty: &str) -> serde_json::Value {
    serde_json::json!({"name":n,"declared_type":ty})
}
fn table(n: &str, columns: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({"name":n,"columns":columns})
}

#[test]
fn exact_names_cid_order_and_empty_types_caption_without_guessing() {
    let input = ok(serde_json::json!([
        table("", vec![row("", ""), row("second", "NUMERIC(9,2)")]),
        table("Ω表", vec![row("λ😀", "TEXT"), row("a\n", "ANY")]),
    ]));
    let mut crlf = input[..input.len() - 1].to_owned();
    crlf.extend_from_slice(b"\r\n");
    let got = catalog(&crlf).unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].name, "");
    assert_eq!(got[0].columns[0].declared_type, "");
    assert_eq!(got[1].columns[0].name, "λ😀");
    assert_eq!(got[1].columns[1].name, "a\n");
    assert!(catalog(&ok(serde_json::json!([]))).unwrap().is_empty());
}

#[test]
fn json_rows_ddl_names_schema_and_extra_frames_fail_closed() {
    let col = row("x", "TEXT");
    assert_eq!(
        catalog(&ok(serde_json::json!([
            table("B", vec![col.clone()]),
            table("A", vec![col.clone()])
        ])))
        .err(),
        Some(Failure::InvalidReply)
    );
    assert!(catalog(&ok(serde_json::json!([
        table("Upper", vec![col.clone()]),
        table("upper", vec![col.clone()])
    ])))
    .is_err());
    assert!(catalog(&ok(serde_json::json!([table(
        "test",
        vec![col.clone(), row("X", "TEXT")]
    )])))
    .is_err());
    assert!(catalog(&ok(serde_json::json!([table("sqlite_master", vec![col])]))).is_err());
    for input in [
        b"{\"format\":\"forma-sqlite-catalog\",\"version\":2,\"schema\":\"main\",\"tables\":[]}\n".as_slice(),
        b"{\"format\":\"forma-sqlite-catalog\",\"version\":1,\"schema\":\"temp\",\"tables\":[]}\n",
        b"{\"format\":\"forma-sqlite-catalog\",\"version\":1,\"schema\":\"main\",\"tables\":[],\"sql\":\"forbidden\"}\n",
        b"{\"format\":\"forma-sqlite-catalog\",\"version\":1,\"schema\":\"main\",\"tables\":[{\"name\":\"x\",\"columns\":[{\"name\":\"x\",\"declared_type\":\"TEXT\",\"default\":\"not allowed\"}]}]}\n",
        b"{\"format\":\"forma-sqlite-catalog\",\"version\":1,\"schema\":\"main\",\"tables\":[]}\n\n",
        b"\xFF\n",
    ] {
        assert_eq!(catalog(input).err(), Some(Failure::InvalidReply));
    }
}

#[test]
fn bounds_are_all_or_nothing_in_wire_and_response() {
    let mut t = Vec::new();
    for i in 0..5 {
        t.push(table(
            &format!("t{i}"),
            (0..256).map(|c| row(&format!("c{c}"), "")).collect(),
        ));
    }
    assert_eq!(
        catalog(&ok(serde_json::json!(t))).err(),
        Some(Failure::LimitsExceeded)
    );
    assert_eq!(
        catalog(&vec![b'a'; MAX_FRAME + 1]).err(),
        Some(Failure::LimitsExceeded)
    );
    assert_eq!(
        response(RunResult {
            exit_code: Some(0),
            stdout: ok(serde_json::json!([])),
            stdout_truncated: true,
            ..Default::default()
        })
        .err(),
        Some(Failure::LimitsExceeded)
    );
    assert_eq!(
        response(RunResult {
            timed_out: true,
            ..Default::default()
        })
        .err(),
        Some(Failure::Timeout)
    );
}

#[test]
fn expects_one_inert_versioned_error_no_mixed_or_raw_output() {
    let e = b"{\"format\":\"forma-sqlite-catalog-error\",\"version\":1,\"code\":\"wal_with_companions\"}\r\n";
    assert_eq!(
        response(RunResult {
            exit_code: Some(1),
            stderr: e.to_vec(),
            ..Default::default()
        })
        .err(),
        Some(Failure::WalWithCompanions)
    );
    assert_eq!(
        response(RunResult {
            exit_code: Some(1),
            stderr: e.to_vec(),
            stdout: vec![1],
            ..Default::default()
        })
        .err(),
        Some(Failure::InvalidReply)
    );
    assert_eq!(
        response(RunResult {
            exit_code: Some(1),
            stderr: b"foo /private/unknown/path\n".to_vec(),
            ..Default::default()
        })
        .err(),
        Some(Failure::InvalidReply)
    );
    assert_eq!(
        response(RunResult {
            exit_code: Some(0),
            stdout: ok(serde_json::json!([])),
            stderr: e.to_vec(),
            ..Default::default()
        })
        .err(),
        Some(Failure::InvalidReply)
    );
    assert!(Failure::JournalCompanions.journal_policy());
    assert!(!Failure::Timeout.journal_policy());
}

#[test]
fn mutating_or_hidden_characters_stay_inert_and_distinct() {
    assert_eq!(display("a\n\\n\u{202e}人"), "a\\n\\\\n\\u{202e}人");
    assert!(display(&"😀".repeat(150)).ends_with('…'));
    assert_eq!(display("ε \t名"), "ε \\t名");
}

fn snapshot(v: &mut Viewer, tab: TabId, epoch: u64) {
    v.snapshot = Some(Snapshot {
        tab,
        catalog: epoch,
        path: PathBuf::from("synthetic.sqlite"),
    });
    v.shared.epoch.store(epoch, Ordering::Release);
}
fn key(tab: TabId, catalog: u64, epoch: u64, target: Target) -> Key {
    Key {
        tab,
        catalog,
        epoch,
        target,
    }
}
fn rows(key: Key) -> Reply {
    Reply {
        key,
        data: Ok(Data::Rows(Sample {
            rows: vec![],
            truncated: false,
        })),
    }
}
fn ready(tab: TabId) -> Viewer {
    let mut v = Viewer::new(|_| {});
    snapshot(&mut v, tab, 8);
    v.state = State::Ready(
        catalog(&ok(serde_json::json!([
            table("A", vec![row("a", ""), row("b", "TEXT")]),
            table("B", vec![row("c", "INTEGER")]),
            table("C", (0..33).map(|i| row(&format!("v{i}"), "")).collect())
        ])))
        .unwrap(),
    );
    v
}

#[test]
fn tab_changed_away_back_same_snapshot_and_duplicate_are_stale() {
    let mut v = Viewer::new(|_| {});
    let r = |tab, epoch| Reply {
        key: key(tab, epoch, epoch, Target::Catalog),
        data: Ok(Data::Catalog(vec![])),
    };
    snapshot(&mut v, 4, 8);
    v.key = Some(key(4, 8, 8, Target::Catalog));
    v.state = State::Loading;
    assert!(!v.accept(5, r(4, 8)));
    v.close();
    assert!(!v.accept(4, r(4, 8)));
    snapshot(&mut v, 4, 9);
    v.state = State::Loading;
    v.key = Some(key(4, 9, 9, Target::Catalog));
    assert!(!v.accept(4, r(4, 8)));
    assert!(v.accept(4, r(4, 9)));
    assert!(!v.accept(4, r(4, 9)));
}

#[test]
fn focus_navigation_and_disabled_table_never_queue_rows() {
    let mut v = ready(4);
    assert_eq!(v.focus(true), Focus::Tables);
    assert_eq!(v.keyboard_action(true, false, false), None);
    v.cycle_focus(false, true);
    assert_eq!(v.focus(true), Focus::Detail);
    assert_eq!(v.keyboard_action(true, false, false), None);
    v.cycle_focus(false, true);
    assert_eq!(v.keyboard_action(true, false, false), Some(Action::Preview));
    assert_eq!(v.keyboard_action(true, true, false), None);
    assert_eq!(v.keyboard_action(true, false, true), None);
    assert_eq!(v.keyboard_action(false, false, false), None);
    assert!(!v.activate(4, false, Action::Preview));
    assert!(!v.activate(9, true, Action::Preview));
    v.cycle_focus(false, true);
    assert_eq!(v.focus(true), Focus::Relationships);
    assert_eq!(
        v.keyboard_action(true, false, false),
        Some(Action::InspectRelationships)
    );
    v.cycle_focus(false, true);
    assert_eq!(v.focus(true), Focus::Tables);
    v.cycle_focus(true, true);
    assert_eq!(v.focus(true), Focus::Relationships);
    v.reflow(2, 2, false);
    assert_eq!(v.focus(true), Focus::Detail);
    v.select_table(2, 2);
    assert!(!v.can_sample_selection());
    assert!(!v.activate(4, true, Action::Preview));
    assert!(v.key.is_none());
    assert!(v.shared.queue.lock().unwrap().latest.is_none());
}

#[test]
fn explicit_rows_bound_to_kind_tab_catalog_selection_and_latest_epoch() {
    let mut v = ready(4);
    v.select_column(1, 1);
    assert!(v.activate(4, true, Action::Preview));
    let old = v.key.unwrap();
    assert_eq!((old.catalog, old.target), (8, Target::Rows(0)));
    assert!(matches!(v.rows, Rows::Loading));
    assert_eq!(v.focus(true), Focus::Detail);
    assert!(!v.activate(4, true, Action::Preview));
    assert!(!v.accept(5, rows(old)));
    assert!(!v.accept(4, rows(Key { catalog: 7, ..old })));
    assert!(!v.accept(
        4,
        rows(Key {
            target: Target::Rows(1),
            ..old
        })
    ));
    assert!(!v.accept(
        4,
        Reply {
            key: old,
            data: Ok(Data::Catalog(vec![]))
        }
    ));
    assert!(v.activate(4, false, Action::Back));
    assert!(!v.showing_rows());
    assert_eq!((v.selection.column, v.selection.column_start), (1, 1));
    assert_ne!(v.shared.epoch.load(Ordering::Acquire), old.epoch);
    assert!(v.shared.queue.lock().unwrap().latest.is_none());
    assert!(!v.accept(4, rows(old)));

    assert!(v.activate(4, true, Action::Preview));
    let before_reselect = v.key.unwrap();
    v.select_table(1, 2);
    v.select_table(0, 2);
    assert!(!v.accept(4, rows(before_reselect)));
    assert!(v.activate(4, true, Action::Preview));
    let current = v.key.unwrap();
    assert_ne!(current.epoch, before_reselect.epoch);
    v.reflow(1, 1, false);
    assert_eq!(v.key, Some(current)); // resize alone never starts a new read
    assert!(v.accept(4, rows(current)));
    assert!(!v.accept(4, rows(current)));
    assert!(matches!(v.rows, Rows::Ready(_)));
    v.close();
    assert!(!v.showing_rows() && v.snapshot.is_none());
    assert!(!v.accept(4, rows(current)));
}

#[test]
fn navigating_real_rows_resets_column_view_and_keeps_index_visible() {
    let mut v = Viewer::new(|_| {});
    v.state = State::Ready(
        (0..10)
            .map(|i| Table {
                name: format!("T{i}"),
                columns: (0..12)
                    .map(|j| Column {
                        name: format!("c{j}"),
                        declared_type: "TEXT".to_owned(),
                    })
                    .collect(),
                sampleable: true,
                inspectable: true,
            })
            .collect(),
    );
    v.step(List::Tables, 7, 3);
    assert_eq!((v.selection.table, v.selection.table_start), (7, 5));
    v.step(List::Columns, 30, 5);
    assert_eq!((v.selection.column, v.selection.column_start), (11, 7));
    v.step(List::Tables, -100, 8);
    assert_eq!(
        (
            v.selection.table,
            v.selection.column,
            v.selection.column_start
        ),
        (0, 0, 0)
    );
}

#[test]
fn relationship_action_never_queries_on_selection_or_accepts_stale_and_wrong_result() {
    let mut viewer = ready(4);
    for selection in [1, 2, 0] {
        viewer.select_table(selection, 3);
        assert!(viewer.key.is_none() && viewer.shared.queue.lock().unwrap().latest.is_none());
        assert!(!viewer.showing_detail());
    }
    assert!(!viewer.activate(4, false, Action::InspectRelationships));
    assert!(!viewer.activate(9, true, Action::InspectRelationships));
    viewer.select_table(2, 3);
    assert!(!viewer.can_sample_selection());
    assert!(viewer.relationship_action(true)); // metadata works on a wide catalog selection
    assert!(viewer.activate(4, true, Action::InspectRelationships));
    let old = viewer.key.unwrap();
    let refusal = |key| Reply {
        key,
        data: Err(Failure::SelectionMismatch),
    };
    assert_eq!(old.target, Target::Relationships(2));
    assert!(matches!(viewer.relationships, Relationships::Loading));
    assert!(!viewer.activate(4, true, Action::InspectRelationships));
    assert!(!viewer.accept(4, rows(old)));
    assert!(!viewer.accept(9, refusal(old)));
    viewer.select_table(1, 3);
    assert!(!viewer.showing_detail() && viewer.shared.queue.lock().unwrap().latest.is_none());
    assert!(!viewer.accept(4, refusal(old)));
    assert!(viewer.activate(4, true, Action::InspectRelationships));
    let new = viewer.key.unwrap();
    viewer.reflow(2, 2, false);
    assert_eq!(viewer.key, Some(new));
    assert!(viewer.accept(4, refusal(new)));
    assert!(matches!(
        viewer.relationships,
        Relationships::Refused(Failure::SelectionMismatch)
    ));
    assert!(!viewer.accept(4, refusal(new)));
    assert!(viewer.activate(4, false, Action::Back));
    assert!(!viewer.showing_detail());
    assert!(viewer.activate(4, true, Action::Preview));
    assert!(!viewer.accept(4, refusal(new)));
    let last = viewer.key.unwrap();
    viewer.close();
    assert!(!viewer.accept(4, rows(last)));
}
