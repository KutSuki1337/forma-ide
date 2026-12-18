use forma_data::{
    schema_migration::{compare_schema, MigrationPlan},
    SqliteSession,
    TransactionEnd::Commit,
};
use rusqlite::Connection;
use std::path::Path;
use tempfile::tempdir;

fn db(path: &Path, sql: &str) -> SqliteSession {
    SqliteSession::create_new(path).unwrap();
    Connection::open(path).unwrap().execute_batch(sql).unwrap();
    SqliteSession::open_existing(path).unwrap()
}
fn apply(
    plan: MigrationPlan,
    target: &mut SqliteSession,
    reference: &SqliteSession,
) -> forma_data::schema_migration::Result<usize> {
    let phrase = plan.approval().unwrap().to_owned();
    plan.apply(target, reference, &phrase)
}

const A:&str="CREATE TABLE notes(id INTEGER PRIMARY KEY, label TEXT); INSERT INTO notes VALUES(9223372036854775807, 'строка 🦀'),(-1,CAST(x'FF00' as TEXT));";
const B:&str="CREATE TABLE notes(id INTEGER PRIMARY KEY, label TEXT, memo TEXT); CREATE UNIQUE INDEX notes_label ON notes(label COLLATE NOCASE DESC); CREATE TABLE logs(id INTEGER PRIMARY KEY,note TEXT NOT NULL); CREATE INDEX log_notes ON logs(note);";

#[test]
fn actual_forward_plan_rolls_back_on_validation_then_applies_without_user_data_changes() {
    let temp = tempdir().unwrap();
    let target = temp.path().join("target.sqlite");
    let reference = temp.path().join("reference.sqlite");
    let mut t = db(&target, A);
    let r = db(&reference, B);
    let initial = compare_schema(&t, &r).unwrap().render();
    assert!(
        initial.contains("+ table") && initial.contains("+ column") && initial.contains("+ index")
    );
    let plan = MigrationPlan::create(&t, &r).unwrap();
    assert!(!plan.blocked(), "{}", plan.render());
    assert_eq!(plan.steps(), 4);
    assert_eq!(plan.validate(&mut t, &r).unwrap(), 4);
    assert_eq!(compare_schema(&t, &r).unwrap().render(), initial);
    let stale = plan.approval().unwrap().to_owned();
    let plan = MigrationPlan::create(&t, &r).unwrap();
    assert!(plan.apply(&mut t, &r, &stale).is_err());
    assert_eq!(
        apply(MigrationPlan::create(&t, &r).unwrap(), &mut t, &r).unwrap(),
        4
    );
    let disk = Connection::open(target).unwrap();
    let parts = disk
        .query_row("SELECT count(memo), count(*) FROM notes", [], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .unwrap();
    assert_eq!(parts, (0, 2));
    let values = disk
        .query_row(
            "SELECT hex(label), typeof(label) FROM notes WHERE id=-1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .unwrap();
    assert_eq!(values, ("FF00".into(), "text".into()));
    assert!(compare_schema(&t, &r).unwrap().changes.is_empty());
    let noop = MigrationPlan::create(&t, &r).unwrap();
    assert_eq!(noop.steps(), 0);
    assert!(!noop.blocked());
    assert!(noop.approval().is_none());
}

#[test]
fn runtime_unique_error_rolls_back_every_prior_statement() {
    let temp = tempdir().unwrap();
    let mut t=db(&temp.path().join("target.sqlite"),"CREATE TABLE notes(id INTEGER PRIMARY KEY,label TEXT); INSERT INTO notes VALUES(1,'same'),(2,'same');");
    let r = db(&temp.path().join("ref.sqlite"), B);
    let plan = MigrationPlan::create(&t, &r).unwrap();
    assert!(!plan.blocked());
    assert!(plan.validate(&mut t, &r).is_err());
    assert!(apply(plan, &mut t, &r).is_err());
    assert!(t.query("SELECT memo FROM notes").is_err());
    assert!(t.query("SELECT * FROM logs").is_err());
    assert_eq!(t.query("SELECT * FROM notes").unwrap().rows.len(), 2);
}

#[test]
fn compare_affinity_constraints_and_index_changes_without_showing_raw_values() {
    let temp = tempdir().unwrap();
    let t=db(&temp.path().join("a.sqlite"),"CREATE TABLE owners(id INTEGER PRIMARY KEY); CREATE TABLE notes(id INTEGER PRIMARY KEY,owner INTEGER REFERENCES owners(id) ON DELETE CASCADE,label TEXT DEFAULT 'private fixture A' CHECK(length(label)>0)); CREATE INDEX item_key ON notes(label COLLATE NOCASE DESC);");
    let r=db(&temp.path().join("b.sqlite"),"CREATE TABLE owners(id INTEGER PRIMARY KEY); CREATE TABLE notes(id INTEGER PRIMARY KEY,owner TEXT NOT NULL REFERENCES owners(id) ON DELETE SET NULL,label TEXT DEFAULT 'private fixture B' CHECK(length(label)>1)); CREATE UNIQUE INDEX item_key ON notes(label COLLATE BINARY ASC);");
    let diff = compare_schema(&t, &r).unwrap().render();
    for detail in [
        "INTEGER -> TEXT",
        "NOT NULL",
        "FOREIGN KEY",
        "DEFAULT",
        "additional constraints",
        "non-unique -> unique",
    ] {
        assert!(diff.contains(detail), "{diff}");
    }
    assert!(!diff.contains("private fixture") && !diff.contains("length("));
    let plan = MigrationPlan::create(&t, &r).unwrap();
    assert!(plan.blocked());
    assert!(plan.approval().is_none());
}

#[test]
fn drop_rename_generated_and_reference_or_target_changes_need_new_review() {
    let temp = tempdir().unwrap();
    let mut target = db(&temp.path().join("t.sqlite"), A);
    let mut reference = db(&temp.path().join("r.sqlite"), B);
    let p = MigrationPlan::create(&target, &reference).unwrap();
    reference
        .transaction("CREATE TABLE additional(a TEXT)", Commit)
        .unwrap();
    assert!(p.validate(&mut target, &reference).is_err());
    let p = MigrationPlan::create(&target, &reference).unwrap();
    target
        .transaction("CREATE TABLE user_notes(a TEXT)", Commit)
        .unwrap();
    assert!(apply(p, &mut target, &reference).is_err());
    assert!(MigrationPlan::create(&target, &reference)
        .unwrap()
        .blocked());
    let generated=db(&temp.path().join("g.sqlite"),"CREATE TABLE notes(id INTEGER PRIMARY KEY,label TEXT,memo AS (length(label))); CREATE TABLE user_notes(a TEXT);");
    assert!(MigrationPlan::create(&target, &generated)
        .unwrap()
        .blocked());
    let required=db(&temp.path().join("n.sqlite"),"CREATE TABLE notes(id INTEGER PRIMARY KEY,label TEXT,memo TEXT NOT NULL); CREATE TABLE user_notes(a TEXT);");
    assert!(MigrationPlan::create(&target, &required).unwrap().blocked());
}
