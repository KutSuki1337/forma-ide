use forma_data::cell_edit::{Draft, Review, MAX_DRAFT_BYTES};
use forma_data::Cell;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

struct Fixture {
    root: tempfile::TempDir,
    file: PathBuf,
}
impl Fixture {
    fn new(sql: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("selected.sqlite");
        run(&file, sql);
        Self { root, file }
    }
}
fn run(path: &Path, sql: &str) {
    Connection::open(path).unwrap().execute_batch(sql).unwrap();
}
fn read<T: rusqlite::types::FromSql>(file: &Path, sql: &str) -> T {
    Connection::open(file)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}
fn draft(table: &str, column: &str, key: Value, first: Value, next: Value) -> Draft {
    Draft::from_json(
        &serde_json::to_vec(&json!([
            "FORMA-SQLITE-CELL-EDIT",
            1,
            table,
            column,
            key,
            first,
            next
        ]))
        .unwrap(),
    )
    .unwrap()
}
fn rowid_draft() -> Draft {
    draft(
        "items",
        "target",
        json!([["id", ["integer", "1"]]]),
        json!(["blob", "00ff"]),
        json!(["text", "proposal-fixture-fresh"]),
    )
}
fn ordinary() -> Fixture {
    Fixture::new(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, target, sibling);\
         INSERT INTO items VALUES(1, x'00ff', 'fixture-one'),(2, NULL,'fixture-two');",
    )
}
fn error(review: Result<Review, forma_data::strict_read_only::Error>, fact: &str) {
    let error = review.expect_err("cell draft should fail").to_string();
    assert!(error.contains(fact), "{error}");
}

#[test]
fn exact_compound_key_collation_unicode_and_redacted_preview() {
    let table = "Экспонаты \"угол\"";
    let column = "значение \"ячейки\"";
    let fixture = Fixture::new(
        "CREATE TABLE \"Экспонаты \"\"угол\"\"\"(\"ключ A\" TEXT COLLATE NOCASE, \"ключ'B\" BLOB,\
          \"значение \"\"ячейки\"\"\" BLOB, memo TEXT, PRIMARY KEY(\"ключ A\" COLLATE BINARY, \"ключ'B\" DESC)) WITHOUT ROWID;\
         INSERT INTO \"Экспонаты \"\"угол\"\"\" VALUES('Upper', x'00fb', CAST(x'ff00' AS TEXT), 'fixture-neighbor-no-output'),\
          ('upper', x'00fb', x'55', 'fixture-other-row-no-output');\
         CREATE VIEW unused AS SELECT * FROM absent_fixture_object;",
    );
    let db_before = fs::read(&fixture.file).unwrap();
    let draft = draft(
        table,
        column,
        json!([["ключ A", ["text", "Upper"]], ["ключ'B", ["blob", "00fb"]]]),
        json!(["text-bytes", "ff00"]),
        json!(["text", "proposal-fixture-no-output"]),
    );
    assert!(!format!("{draft:?}").contains("proposal"));
    let review = Review::preview_on(&fixture.file, draft).unwrap();
    assert!(!format!("{review:?}").contains("proposal"));
    assert_eq!(review.preview().table(), table);
    assert_eq!(review.preview().column(), column);
    assert_eq!(review.preview().primary_key()[0].column, "ключ A");
    assert_eq!(review.preview().primary_key()[1].position, 2);
    assert_eq!(review.preview().current_storage_class(), "text");
    let mut json = Vec::new();
    review.preview().write_json(&mut json).unwrap();
    let text = std::str::from_utf8(&json).unwrap();
    for private in [
        "Upper",
        "00fb",
        "ff00",
        "fixture-neighbor",
        "proposal-fixture",
        "PRIMARY KEY",
        "absent_fixture_object",
        "selected.sqlite",
    ] {
        assert!(
            !text.contains(private),
            "read-only preview disclosed {private}"
        );
    }
    let report: Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(report["exact_expected_value_matched"], true);
    assert_eq!(report["updated"], false);
    assert_eq!(report["update_available"], false);
    assert_eq!(report["constraints_evaluated"], false);
    assert_eq!(report["values_included"], false);
    review.revalidate().unwrap();
    assert_eq!(fs::read(&fixture.file).unwrap(), db_before);
    assert_eq!(fs::read_dir(fixture.root.path()).unwrap().count(), 1);
}

#[test]
fn full_row_compare_rejects_same_count_selected_and_sibling_changes() {
    let fixture = ordinary();
    let count = read::<i64>(&fixture.file, "SELECT count(*) FROM items");
    let size = fs::metadata(&fixture.file).unwrap().len();
    let review = Review::preview_on(&fixture.file, rowid_draft()).unwrap();
    // Same physical database size, same count and unchanged selected cell.
    run(
        &fixture.file,
        "UPDATE items SET sibling='fixture-ONE' WHERE id=1",
    );
    assert_eq!(
        count,
        read::<i64>(&fixture.file, "SELECT count(*) FROM items")
    );
    assert_eq!(size, fs::metadata(&fixture.file).unwrap().len());
    assert_eq!(
        read::<Vec<u8>>(&fixture.file, "SELECT target FROM items WHERE id=1"),
        vec![0, 255]
    );
    assert!(review
        .revalidate()
        .unwrap_err()
        .to_string()
        .contains("row changed"));

    let review = Review::preview_on(&fixture.file, rowid_draft()).unwrap();
    run(
        &fixture.file,
        "UPDATE items SET target=CAST(x'00ff' AS TEXT) WHERE id=1",
    );
    assert_eq!(
        read::<String>(&fixture.file, "SELECT typeof(target) FROM items WHERE id=1"),
        "text"
    );
    assert!(review
        .revalidate()
        .unwrap_err()
        .to_string()
        .contains("row changed"));
    error(
        Review::preview_on(&fixture.file, rowid_draft()),
        "expected value does not exactly match",
    );
}

#[test]
fn change_to_different_row_is_not_reported_as_selected_row_or_schema_change() {
    let fixture = ordinary();
    let review = Review::preview_on(&fixture.file, rowid_draft()).unwrap();
    run(
        &fixture.file,
        "UPDATE items SET target=1, sibling='fixture-TWO' WHERE id=2",
    );
    review.revalidate().unwrap();
    let review = Review::preview_on(&fixture.file, rowid_draft()).unwrap();
    run(&fixture.file, "BEGIN; DELETE FROM items WHERE id=1; INSERT INTO items VALUES(3, x'00ff','fixture-one'); COMMIT;");
    assert_eq!(read::<i64>(&fixture.file, "SELECT count(*) FROM items"), 2);
    assert!(review
        .revalidate()
        .unwrap_err()
        .to_string()
        .contains("row changed"));
}

#[test]
fn schema_compare_uses_exact_catalog_not_only_schema_cookie() {
    let fixture = ordinary();
    let version = read::<i64>(&fixture.file, "PRAGMA main.schema_version");
    let review = Review::preview_on(&fixture.file, rowid_draft()).unwrap();
    run(
        &fixture.file,
        &format!(
            "CREATE INDEX fixture_index ON items(sibling); PRAGMA main.schema_version={version};"
        ),
    );
    assert_eq!(
        read::<i64>(&fixture.file, "PRAGMA main.schema_version"),
        version
    );
    let error = review.revalidate().unwrap_err().to_string();
    assert!(error.contains("schema changed") && !error.contains("fixture_index"));
}

#[cfg(unix)]
#[test]
fn identical_file_replacement_does_not_confirm_a_review() {
    let fixture = ordinary();
    let review = Review::preview_on(&fixture.file, rowid_draft()).unwrap();
    let renamed = fixture.root.path().join("original.sqlite");
    fs::rename(&fixture.file, &renamed).unwrap();
    fs::copy(&renamed, &fixture.file).unwrap();
    assert_eq!(fs::read(&fixture.file).unwrap(), fs::read(renamed).unwrap());
    assert!(matches!(
        review.revalidate(),
        Err(forma_data::strict_read_only::Error::Changed)
    ));
}

#[test]
fn refuses_collation_and_type_coercions_and_requires_declared_key_order() {
    let fixture = Fixture::new(
        "CREATE TABLE ordinary(a TEXT, b INTEGER, val, PRIMARY KEY(a COLLATE NOCASE, b));\
             INSERT INTO ordinary VALUES('Fixture', 9223372036854775807, NULL);\
             CREATE TABLE numeric_key(p INT PRIMARY KEY, x);\
             INSERT INTO numeric_key VALUES(1, 0.125);",
    );
    let correct = json!([
        ["a", ["text", "Fixture"]],
        ["b", ["integer", "9223372036854775807"]],
    ]);
    let lower = json!([
        ["a", ["text", "fixture"]],
        ["b", ["integer", "9223372036854775807"]],
    ]);
    let swapped = json!([correct[1], correct[0]]);
    let tagged_null = json!(["null"]);
    let blob = json!(["blob", ""]);
    let key = |k| draft("ordinary", "val", k, tagged_null.clone(), blob.clone());
    Review::preview_on(&fixture.file, key(correct))
        .unwrap()
        .revalidate()
        .unwrap();
    error(
        Review::preview_on(&fixture.file, key(lower)),
        "no row matches the exact typed",
    );
    error(
        Review::preview_on(&fixture.file, key(swapped)),
        "full declared primary key in order",
    );
    let numeric = |k: Value, n| {
        draft(
            "numeric_key",
            "x",
            k,
            json!(["real", n]),
            tagged_null.clone(),
        )
    };
    let real_key = json!([["p", ["real", "3ff0000000000000"]]]);
    let integer_key = json!([["p", ["integer", "1"]]]);
    error(
        Review::preview_on(&fixture.file, numeric(real_key, "3fc0000000000000")),
        "no row matches the exact typed",
    );
    error(
        Review::preview_on(
            &fixture.file,
            numeric(integer_key.clone(), "3fc0000000000001"),
        ),
        "expected value does not exactly match",
    );
    Review::preview_on(&fixture.file, numeric(integer_key, "3fc0000000000000"))
        .unwrap()
        .revalidate()
        .unwrap();
}

#[test]
fn refuses_unsafe_or_unknown_tables_keys_columns_and_nulls() {
    let fixture = unsupported_fixture();
    let key = json!([["id", ["integer", "1"]]]);
    for (table, column, need) in [
        ("triggered", "target", "table with triggers"),
        ("generated", "target", "generated or hidden"),
        ("no_declared_key", "target", "full declared primary key"),
        ("ordinary_view", "target", "exact ordinary"),
        ("MixedCase", "target", "exact ordinary"),
        ("plain", "unknown", "target column not found"),
        ("plain", "id", "primary key change"),
    ] {
        let draft = draft(
            table,
            column,
            key.clone(),
            json!(["integer", "2"]),
            json!(["integer", "3"]),
        );
        error(Review::preview_on(&fixture.file, draft), need);
    }
    error(
        Review::preview_on(
            &fixture.file,
            draft(
                "plain",
                "target",
                key,
                json!(["integer", "2"]),
                json!(["null"]),
            ),
        ),
        "NOT NULL",
    );
    let virtual_db = Fixture::new("CREATE VIRTUAL TABLE fake_search USING fts5(title); CREATE TABLE plain(id INTEGER PRIMARY KEY, target); INSERT INTO plain VALUES(1,2);");
    for table in ["fake_search", "fake_search_content", "plain"] {
        let draft = draft(
            table,
            "target",
            json!([["id", ["integer", "1"]]]),
            json!(["integer", "2"]),
            json!(["null"]),
        );
        error(
            Review::preview_on(&virtual_db.file, draft),
            "virtual or shadow",
        );
    }
}

// A named fixture-only builder keeps unrelated refusal metadata in a database
// without any virtual tables, so each reason is independently reached.
fn unsupported_fixture() -> Fixture {
    Fixture::new("CREATE TABLE triggered(id INTEGER PRIMARY KEY, target);\
             CREATE TRIGGER fixture_trig AFTER UPDATE ON TRIGGERED BEGIN SELECT 1; END;\
             CREATE TABLE generated(id INTEGER PRIMARY KEY, target, g AS (typeof(target)));\
             CREATE TABLE no_declared_key(id INTEGER, target);\
             CREATE VIEW ordinary_view AS SELECT id,target FROM triggered;\
             CREATE TABLE mixedcase(id INTEGER PRIMARY KEY, target);\
             CREATE TABLE plain(id INTEGER PRIMARY KEY, target NOT NULL); INSERT INTO plain VALUES(1,2);")
}

#[test]
fn bounds_input_schema_and_row_and_refuses_wal_or_non_utf8() {
    assert!(Draft::from_json(&vec![0; MAX_DRAFT_BYTES + 1])
        .unwrap_err()
        .to_string()
        .contains("32 KiB"));
    assert!(Draft::from_json(br#"["FORMA-SQLITE-CELL-EDIT",1,"items","target",[["id",["null"]]],["null"],["integer","1"]]"#)
        .unwrap_err().to_string().contains("cannot be NULL"));
    assert!(Draft::new(
        "items".into(),
        "target".into(),
        vec![("id".into(), Cell::Integer(1))],
        Cell::Blob(vec![0; 8193]),
        Cell::Null
    )
    .unwrap_err()
    .to_string()
    .contains("value byte limits"));
    let fixture = ordinary();
    run(
        &fixture.file,
        "UPDATE items SET sibling=zeroblob(70000) WHERE id=1",
    );
    error(
        Review::preview_on(&fixture.file, rowid_draft()),
        "row byte limit",
    );
    let fixture = ordinary();
    let payload = "f".repeat(32_000);
    for i in 0..10 {
        run(
            &fixture.file,
            &format!("CREATE TABLE padded_{i}(v DEFAULT '{payload}')"),
        );
    }
    error(
        Review::preview_on(&fixture.file, rowid_draft()),
        "schema byte limit",
    );
    let utf16 = Fixture::new("PRAGMA encoding='UTF-16le'; CREATE TABLE items(id INTEGER PRIMARY KEY, target); INSERT INTO items VALUES(1,x'00ff');");
    error(
        Review::preview_on(&utf16.file, rowid_draft()),
        "requires a UTF-8 database",
    );
    let fixture = ordinary();
    run(&fixture.file, "PRAGMA journal_mode=WAL");
    let original = fs::read(&fixture.file).unwrap();
    assert_eq!(fs::read_dir(fixture.root.path()).unwrap().count(), 1);
    error(
        Review::preview_on(&fixture.file, rowid_draft()),
        "refused the WAL database before opening SQLite",
    );
    assert_eq!(fs::read(&fixture.file).unwrap(), original);
    assert_eq!(fs::read_dir(fixture.root.path()).unwrap().count(), 1);
}
