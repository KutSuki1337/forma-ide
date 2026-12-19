use super::*;
use serde_json::{json, Value};

fn table() -> Table {
    Table {
        name: "Ω表".into(),
        columns: vec![Column {
            name: "λ列".into(),
            declared_type: "NUMERIC(9,2)".into(),
        }],
        sampleable: true,
        inspectable: true,
    }
}
fn encode(rows: Vec<Vec<Value>>, truncated: bool) -> Vec<u8> {
    format!(
        "{}\n",
        json!({
            "format": "forma-sqlite-table-sample", "version": 1, "schema": "main",
            "table": "Ω表", "columns":[{"name":"λ列","declared_type":"NUMERIC(9,2)"}],
            "rows": rows, "truncated": truncated,
        })
    )
    .into_bytes()
}
fn one(cell: Value) -> Vec<u8> {
    encode(vec![vec![cell]], false)
}

#[test]
fn exact_path_free_draft_and_json_escaping_limit() {
    let source = table();
    let r = Request::new(&source).unwrap();
    let draft: Value = serde_json::from_slice(&r.bytes).unwrap();
    assert_eq!(
        draft,
        json!([
            "FORMA-SQLITE-TABLE-SAMPLE",
            1,
            "Ω表",
            [["λ列", "NUMERIC(9,2)"]]
        ])
    );
    let column = |i| Column {
        name: format!("c{i}"),
        declared_type: "\u{7f}".repeat(1024),
    };
    let mut dense = table();
    dense.columns = (0..32).map(column).collect();
    assert!(Request::new(&dense).is_none());
    dense.columns.truncate(31);
    assert!(Request::new(&dense).is_some());
    dense.columns[0].declared_type = "\u{0001}".repeat(1024);
    assert!(Request::new(&dense).is_none());
    dense.columns.truncate(1);
    dense.columns[0].declared_type = "x".repeat(1025);
    assert!(Request::new(&dense).is_none());
    dense.columns[0].declared_type = String::new();
    dense.name.clear();
    assert!(Request::new(&dense).is_none());
    dense.name = "sQLiTe_master".into();
    assert!(Request::new(&dense).is_none());
}

#[test]
fn exact_storage_classes_and_explicit_omissions() {
    let cases = [
        (json!({"type":"null"}), "NULL"),
        (json!({"type":"text","text":""}), "TEXT \"\""),
        (
            json!({"type":"integer","decimal":"9223372036854775807"}),
            "INTEGER 9223372036854775807",
        ),
        (
            json!({"type":"integer","decimal":"-9223372036854775808"}),
            "INTEGER -9223372036854775808",
        ),
        (
            json!({"type":"real","ieee754":"8000000000000000"}),
            "REAL -0.0",
        ),
        (
            json!({"type":"text","text":"表λ\n\"\\\u{202e}\u{2028}"}),
            r#"TEXT "表λ\n\"\\\u{202e}\u{2028}""#,
        ),
        (
            json!({"type":"blob","bytes":0,"omitted":true}),
            "BLOB · 0 B · omitted",
        ),
        (
            json!({"type":"text","bytes":257,"omitted":true}),
            "TEXT · 257 B · omitted",
        ),
        (
            json!({"type":"invalid_utf8_text","bytes":1,"omitted":true}),
            "Invalid UTF-8 · 1 B · omitted",
        ),
    ];
    for (wire, shown) in cases {
        let v = decode(&one(wire), &table()).unwrap();
        assert_eq!(v.rows[0][0].display(Lang::En), shown);
    }
    let empty = decode(&encode(vec![], false), &table()).unwrap();
    assert!(empty.rows.is_empty() && !empty.truncated);
    let at_cap = vec![vec![json!({"type":"null"})]; 16];
    for limited in [false, true] {
        let full = decode(&encode(at_cap.clone(), limited), &table()).unwrap();
        assert_eq!(full.truncated, limited);
        assert_eq!(full.rows.len(), 16);
    }
}

#[test]
fn typed_objects_and_canonical_payloads_fail_closed() {
    let source = table();
    for invalid in [
        json!({"type":"null", "text":"unexpected"}),
        json!({"type":"text", "bytes":0,"omitted":true}),
        json!({"type":"text", "text":"", "omitted":null}),
        json!({"type":"text", "text":null, "bytes":257, "omitted":true}),
        json!({"type":"text", "text":"é".repeat(129)}),
        json!({"type":"blob","bytes":1,"omitted":false}),
        json!({"type":"blob","bytes":1,"omitted":true,"text":"not binary display"}),
        json!({"type":"blob","bytes":2147483648u64,"omitted":true}),
        json!({"type":"invalid_utf8_text","bytes":0,"omitted":true}),
        json!({"type":"invalid_utf8_text","bytes":257,"omitted":true}),
        json!({"type":"integer","decimal":"+1"}),
        json!({"type":"integer","decimal":"-0"}),
        json!({"type":"integer","decimal":"9223372036854775808"}),
        json!({"type":"real","ieee754":"3FE0000000000000"}),
        json!({"type":"real","ieee754":"3fe0"}),
        json!({"type":"other"}),
        json!(["null"]),
        Value::Null,
    ] {
        assert_eq!(
            decode(&one(invalid), &source).err(),
            Some(Failure::InvalidReply)
        );
    }

    let good = String::from_utf8(one(json!({"type":"null"}))).unwrap();
    for alternate in [
        good.replace("\"type\":\"null\"", "\"type\":\"null\",\"type\":\"null\""),
        good.replace("\"version\":1", "\"version\":1,\"version\":1"),
        good.replace("\"table\":\"Ω表\"", "\"table\":\"Other\""),
        good.replace(
            "\"declared_type\":\"NUMERIC(9,2)\"",
            "\"declared_type\":\"TEXT\"",
        ),
        concat!(
            r#"{"format":"forma-sqlite-table-sample","version":1,"schema":"main","table":"Ω表","#,
            r#""columns":[["λ列","NUMERIC(9,2)"]],"rows":[],"truncated":false}"#,
            "\n",
        )
        .to_owned(),
        good.replace("\"schema\":\"main\"", "\"schema\":\"unknown\""),
        good.replace(
            "\"format\":\"forma-sqlite-table-sample\"",
            "\"format\":\"forma-sqlite-catalog\"",
        ),
        good.replace("\"version\":1", "\"version\":2"),
        format!("{good}{good}"),
        good.trim().to_owned(),
    ] {
        assert_eq!(
            decode(alternate.as_bytes(), &source).err(),
            Some(Failure::InvalidReply)
        );
    }
    assert!(decode(&encode(vec![], true), &source).is_err());
    assert!(decode(&encode(vec![vec![]], false), &source).is_err());
    assert!(decode(
        &encode(vec![vec![json!({"type":"null"})]; 17], false),
        &source
    )
    .is_err());
    assert_eq!(
        decode(&vec![b'a'; MAX_FRAME + 1], &source).err(),
        Some(Failure::LimitsExceeded)
    );
}

#[test]
fn only_complete_supervised_frames_or_static_refusals() {
    let r = Request::new(&table()).unwrap();
    let normal = || RunResult {
        exit_code: Some(0),
        stdin_written: r.bytes.len(),
        stdout: b"".to_vec(),
        ..RunResult::default()
    };
    let mut good = encode(vec![], false);
    good.pop();
    good.extend_from_slice(b"\r\n");
    assert!(r
        .response(RunResult {
            stdout: good,
            ..normal()
        })
        .is_ok());
    assert_eq!(
        r.response(RunResult {
            stdout_truncated: true,
            ..normal()
        })
        .err(),
        Some(Failure::LimitsExceeded)
    );
    assert_eq!(
        r.response(RunResult {
            stdin_written: 0,
            ..normal()
        })
        .err(),
        Some(Failure::WorkerFailed)
    );
    assert_eq!(
        r.response(RunResult {
            cancelled: true,
            ..normal()
        })
        .err(),
        Some(Failure::WorkerFailed)
    );
    assert_eq!(
        r.response(RunResult {
            timed_out: true,
            ..normal()
        })
        .err(),
        Some(Failure::Timeout)
    );
    assert_eq!(
        r.response(RunResult {
            exit_code: Some(1),
            stderr: b"{\"format\":\"forma-sqlite-table-sample-error\",\"version\":1,\"code\":\"selection_mismatch\"}\n".to_vec(),
            ..normal()
        }).err(),
        Some(Failure::SelectionMismatch)
    );
    assert_eq!(
        r.response(RunResult {
            exit_code: Some(1),
            stderr: b"unrecognized diagnostics\n".to_vec(),
            ..normal()
        })
        .err(),
        Some(Failure::InvalidReply)
    );
    assert_eq!(
        r.response(RunResult {
            exit_code: Some(1),
            stderr: vec![b'a'; MAX_ERROR + 1],
            ..normal()
        })
        .err(),
        Some(Failure::LimitsExceeded)
    );
}
