#!/usr/bin/env python3
"""Independent Python SQLite acceptance of the actual strict catalog worker."""

import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time


MAX_OUTPUT = 256 * 1024


def ident(name):
    return '"' + name.replace('"', '""') + '"'


def literal(name):
    return "'" + name.replace("'", "''") + "'"


def hashed(path):
    return hashlib.sha256(path.read_bytes()).digest()


def names(folder):
    return sorted(item.name for item in folder.iterdir())


def execute(exe, path, *, code=None, extra=(), strict=True, catalog=True):
    args = [str(exe)]
    if strict:
        args.append("--strict-read-only")
    args += [str(path), "schema"]
    if catalog:
        args.append("--catalog-json")
    args += extra
    proc = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=7, check=False)
    if code:
        assert proc.returncode == 1 and not proc.stdout, (proc.returncode, len(proc.stdout))
        assert proc.stderr.endswith(b"\n") and 0 < len(proc.stderr) <= 1024
        assert len(proc.stderr.splitlines()) == 1
        assert json.loads(proc.stderr) == {"format": "forma-sqlite-catalog-error", "version": 1, "code": code}
        return None
    assert proc.returncode == 0 and not proc.stderr, (proc.returncode, proc.stderr)
    if not catalog:
        return proc.stdout
    assert 0 < len(proc.stdout) <= MAX_OUTPUT and proc.stdout.endswith(b"\n")
    assert len(proc.stdout.splitlines()) == 1
    return json.loads(proc.stdout)


def exact_fixture(exe, folder):
    db = folder / "metadata fixture.sqlite"
    table = "Экспонат 'старый' \"α\"; витрина"
    key = "Ключ \u017d"
    target = "Покрытие 'цвет'"
    row_marker = "fixture-value-not-part-of-schema-protocol"
    default_marker = "fixture-default-excluded"
    t, k, c = map(ident, (table, key, target))
    conn = sqlite3.connect(db)
    conn.executescript(f"""
        CREATE TABLE {t}({k} INTEGER PRIMARY KEY AUTOINCREMENT,
            {c} Varying Char(33) DEFAULT {literal(default_marker)},
            stored TEXT AS (hex({c})) STORED,
            computed AS (length({c})) VIRTUAL,
            no_type);
        CREATE TABLE Zeta(z INT, a ANY, b);
        CREATE TABLE alpha(c TEXT, b INTEGER, PRIMARY KEY(c,b)) WITHOUT ROWID;
        CREATE VIEW some_view AS SELECT * FROM absent_fixture_object;
        CREATE INDEX value_order ON {t}({c});
        CREATE TRIGGER synthetic_trigger AFTER UPDATE ON Zeta BEGIN SELECT 'fixture-trigger-excluded'; END;
    """)
    conn.execute(f"INSERT INTO {t}({c}) VALUES(?)", (row_marker,))
    conn.commit()
    conn.close()
    old = hashed(db), names(folder)
    oracle = sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)
    assert oracle.execute(f"SELECT {c} FROM {t}").fetchone()[0] == row_marker
    table_names = [r[0] for r in oracle.execute("SELECT name FROM sqlite_schema WHERE type='table' AND rootpage>0") if not r[0].lower().startswith("sqlite_")]
    expected_tables = [{"name": name, "columns": [
        {"name": row[1], "declared_type": row[2]} for row in oracle.execute(f"PRAGMA main.table_xinfo({literal(name)})")
    ]} for name in sorted(table_names, key=lambda raw: raw.encode("utf-8"))]
    oracle.close()
    assert [entry["name"] for entry in expected_tables] == ["Zeta", "alpha", table]
    assert [col["name"] for col in expected_tables[-1]["columns"]] == [key, target, "stored", "computed", "no_type"]
    assert execute(exe, db) == {"format":"forma-sqlite-catalog", "version":1, "schema":"main", "tables":expected_tables}
    legacy = execute(exe, db, catalog=False)
    assert b"CREATE TABLE" in legacy and default_marker.encode() in legacy
    assert row_marker.encode() not in legacy
    execute(exe, db, code="invalid_arguments", extra=("fixture-extra",))
    execute(exe, db, code="invalid_arguments", strict=False)
    assert (hashed(db), names(folder)) == old

    conn = sqlite3.connect(db)
    try:
        conn.execute("BEGIN EXCLUSIVE")
        deadline = time.monotonic() + 6
        execute(exe, db, code="busy")
        assert time.monotonic() < deadline
    finally:
        conn.rollback()
        conn.close()
    assert (hashed(db), names(folder)) == old


def journal_and_virtual(exe, folder):
    db = folder / "wal fixture.sqlite"
    writer = sqlite3.connect(db)
    try:
        assert writer.execute("PRAGMA journal_mode=WAL").fetchone()[0] == "wal"
        writer.execute("CREATE TABLE fixture(key, val)")
        writer.commit()
        wal = Path(str(db) + "-wal")
        shm = Path(str(db) + "-shm")
        original = hashed(db), hashed(wal), names(folder)
        execute(exe, db, code="wal_with_companions")
        assert (hashed(db), hashed(wal), names(folder)) == original
    finally:
        writer.close()
    assert not wal.exists() and not shm.exists()
    original = hashed(db), names(folder)
    execute(exe, db, code="wal_missing_companions")
    assert (hashed(db), names(folder)) == original

    fixture = folder / "virtual fixture.sqlite"
    conn = sqlite3.connect(fixture)
    conn.executescript("CREATE TABLE plain(v); CREATE VIRTUAL TABLE synthetic USING fts5(title);")
    assert conn.execute("SELECT rootpage FROM sqlite_schema WHERE name='synthetic'").fetchone()[0] == 0
    conn.close()
    original = hashed(fixture), names(folder)
    execute(exe, fixture, code="unsupported_virtual_database")
    assert (hashed(fixture), names(folder)) == original

    empty = folder / "empty fixture.sqlite"
    conn = sqlite3.connect(empty)
    conn.execute("PRAGMA user_version=1")
    conn.close()
    original = hashed(empty), names(folder)
    assert execute(exe, empty) == {"format":"forma-sqlite-catalog", "version":1, "schema":"main", "tables":[]}
    journal = Path(str(empty) + "-journal")
    journal.write_bytes(b"fixture sentinel")
    execute(exe, empty, code="journal_companions")
    assert journal.read_bytes() == b"fixture sentinel"
    journal.unlink()
    assert (hashed(empty), names(folder)) == original


def main():
    exe = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="forma-strict-catalog-oracle-") as temp:
        folder = Path(temp)
        exact_fixture(exe, folder)
        journal_and_virtual(exe, folder)
    print(f"PASS: real strict catalog CLI vs Python SQLite {sqlite3.sqlite_version}: exact names/types, redaction, empty/virtual/WAL/busy outcomes and unchanged SHA-256")


if __name__ == "__main__":
    main()
