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

#[test]
fn tab_changed_away_back_same_snapshot_and_duplicate_are_stale() {
    let mut v = Viewer::new(|_| {});
    let r = |tab, epoch| Reply {
        key: Key { tab, epoch },
        data: Ok(vec![]),
    };
    v.key = Some(Key { tab: 4, epoch: 8 });
    v.state = State::Loading;
    assert!(!v.accept(5, r(4, 8)));
    v.close();
    assert!(!v.accept(4, r(4, 8)));
    v.state = State::Loading;
    v.key = Some(Key { tab: 4, epoch: 9 });
    assert!(!v.accept(4, r(4, 8)));
    assert!(v.accept(4, r(4, 9)));
    assert!(!v.accept(4, r(4, 9)));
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
