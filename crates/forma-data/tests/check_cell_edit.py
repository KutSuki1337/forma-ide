#!/usr/bin/env python3
"""Independent Python SQLite + the actual preview-cell CLI; synthetic data only."""

import hashlib
import json
from pathlib import Path
import sqlite3
import struct
import subprocess
import sys
import tempfile


def ident(name):
    return '"' + name.replace('"', '""') + '"'


def quote_value(name):
    return "'" + name.replace("'", "''") + "'"


def digest(path):
    return hashlib.sha256(path.read_bytes()).digest()


def snapshot(folder):
    return sorted(item.name for item in folder.iterdir())


def tagged(kind, value):
    if kind == "null":
        return [kind]
    if kind == "integer":
        return [kind, str(value)]
    if kind == "real":
        return [kind, struct.pack(">d", value).hex()]
    if kind == "blob":
        return [kind, value.hex()]
    assert kind == "text"
    try:
        return [kind, value.decode("utf-8")]
    except UnicodeDecodeError:
        return ["text-bytes", value.hex()]


def tag_kind(value):
    return "text" if value[0] == "text-bytes" else value[0]


def request(table, column, keys, before, after):
    return ["FORMA-SQLITE-CELL-EDIT", 1, table, column, keys, before, after]


def cli(exe, db, draft, *, strict=False, verdict=None, action="preview-cell", max_input=False):
    prefix = [str(exe)] + (["--strict-read-only"] if strict else [])
    data = b" " * (32768 + 1) if max_input else json.dumps(draft, ensure_ascii=False).encode()
    result = subprocess.run(
        prefix + [str(db), action, "-"], input=data, capture_output=True, timeout=8, check=False
    )
    if verdict is not None:
        assert result.returncode != 0 and result.stdout == b"", result.returncode
        assert verdict.encode() in result.stderr, result.stderr
        return result.stderr
    assert result.returncode == 0 and result.stderr == b"", result.stderr
    return json.loads(result.stdout)


def expected(table, column, key_parts, old_type, new_type):
    return {
        "format": "forma-sqlite-cell-edit-preview", "version": 1,
        "schema": "main", "table": table, "column": column,
        "primary_key": [
            {"column": name, "position": position, "storage_class": storage}
            for position, (name, storage) in enumerate(key_parts, start=1)
        ],
        "current_storage_class": old_type,
        "replacement_storage_class": new_type,
        "exact_expected_value_matched": True,
        "values_included": False, "constraints_evaluated": False,
        "updated": False, "update_available": False,
    }


def check(exe, folder):
    db = folder / "selected fixture.sqlite"
    table = 'Коллекция "эскизы"'
    left, right = "ключ 'А", 'ключ "Б"'
    target = 'элемент "цвет"'
    keep = "fixture neighbor should not be printed"
    key1, key2 = "N-эскиз", b"\x00\xfb\x42"
    old = b"\xff\x00\x90"
    t, l, r, c = map(ident, (table, left, right, target))
    with sqlite3.connect(db) as conn:
        conn.execute(f"""CREATE TABLE {t}({l} TEXT COLLATE NOCASE,{r} BLOB,{c},memo,
                PRIMARY KEY({l} COLLATE BINARY,{r} DESC)) WITHOUT ROWID""")
        conn.execute(f"INSERT INTO {t} VALUES(?,?,CAST(? AS TEXT),?)", (key1, key2, old, keep))
        conn.execute(f"INSERT INTO {t} VALUES(?,?,?,?)", (key1.lower(), key2, b"other", "other row"))
        conn.execute("CREATE VIEW unresolved AS SELECT * FROM absent_fixture_object")
        conn.execute("CREATE TABLE scalars(id INTEGER PRIMARY KEY, target, sibling)")
        conn.executemany("INSERT INTO scalars VALUES(?,?,0)", [
            (1, None), (2, -(2**63)), (3, 0.125), (4, "эскиз\0синий"), (5, b"\x00\x80\xff"),
        ])
        conn.execute("CREATE TABLE guarded(id INTEGER PRIMARY KEY,target)")
        conn.execute("INSERT INTO guarded VALUES(1, NULL)")
        conn.execute("CREATE TRIGGER guarded_change AFTER UPDATE ON GUARDED BEGIN SELECT 'fixture-trigger'; END")
        conn.execute("CREATE TABLE wide(id INTEGER PRIMARY KEY,target,sibling)")
        conn.execute("INSERT INTO wide VALUES(1, NULL, zeroblob(70000))")
    conn.close()

    before, names = digest(db), snapshot(folder)
    conn = sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)
    conn.text_factory = bytes
    pk = [(x[5], x[1].decode()) for x in conn.execute(f"PRAGMA main.table_xinfo({quote_value(table)})") if x[5]]
    assert sorted(pk) == [(1, left), (2, right)]
    sql = f"SELECT typeof({l}),{l},typeof({r}),{r},typeof({c}),{c},memo FROM {t} WHERE {l} COLLATE BINARY=? AND {r}=?"
    observed = conn.execute(sql, (key1, key2)).fetchone()
    assert observed == (b"text", key1.encode(), b"blob", key2, b"text", old, keep.encode())
    left_tag, right_tag, old_tag = (tagged(observed[i].decode(), observed[i+1]) for i in (0, 2, 4))
    proposal = ["text", "fixture-proposed-paint"]
    keys = [[left, left_tag], [right, right_tag]]
    draft = request(table, target, keys, old_tag, proposal)
    report = cli(exe, db, draft)
    assert report == expected(table, target, [(left, "text"), (right, "blob")], "text", "text")
    assert cli(exe, db, draft, strict=True) == report
    rendered = json.dumps(report, ensure_ascii=False)
    for private in [key1, key2.hex(), old.hex(), keep, proposal[1], "absent_fixture_object", str(db)]:
        assert private not in rendered

    for n, value_type, cell in conn.execute("SELECT id,typeof(target),target FROM scalars ORDER BY id"):
        kind = value_type.decode()
        original = tagged(kind, cell)
        next_value = ["blob", "d00d"] if kind != "blob" else ["text-bytes", "ff00"]
        draft = request("scalars", "target", [["id", ["integer", str(n)]]], original, next_value)
        assert cli(exe, db, draft) == expected("scalars", "target", [("id", "integer")], kind, tag_kind(next_value))
    conn.close()

    def reject(draft, reason, **kwargs):
        stderr = cli(exe, db, draft, verdict=reason, **kwargs)
        for private in [old.hex(), keep, proposal[1], "fixture-trigger", str(db), "arbitrary-sql-fixture"]:
            assert private.encode() not in stderr

    reject(request(table, target, keys, ["blob", old.hex()], proposal), "expected value does not exactly match")
    reject(request(table, target, keys[::-1], old_tag, proposal), "full declared primary key")
    reject(request(table, target, [[left, ["text", "absent-row"]], keys[1]], old_tag, proposal), "no row matches")
    reject(request(table.lower(), target, keys, old_tag, proposal), "exact ordinary")
    reject(request("guarded", "target", [["id", ["integer", "1"]]], ["null"], proposal), "table with triggers")
    reject(request("wide", "target", [["id", ["integer", "1"]]], ["null"], proposal), "row byte limit")
    reject({"sql": "arbitrary-sql-fixture"}, "invalid SQLite cell-edit draft shape")
    reject(draft, "32 KiB", max_input=True)
    reject(draft, "unknown action", action="apply-cell")
    assert digest(db) == before and snapshot(folder) == names

    wal = folder / "wal fixture.sqlite"
    writer = sqlite3.connect(wal)
    assert writer.execute("PRAGMA journal_mode=WAL").fetchone()[0] == "wal"
    writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, target)")
    writer.execute("INSERT INTO t VALUES(1,NULL)")
    writer.commit()
    companion = Path(str(wal) + "-wal")
    draft = request("t", "target", [["id", ["integer", "1"]]], ["null"], proposal)
    start = digest(wal), digest(companion), snapshot(folder)
    cli(exe, wal, draft, verdict="existing companions still require WAL coordination")
    assert (digest(wal), digest(companion), snapshot(folder)) == start
    writer.close()
    assert not companion.exists() and not Path(str(wal) + "-shm").exists()
    start = digest(wal), snapshot(folder)
    cli(exe, wal, draft, verdict="regular -wal/-shm companions are missing")
    assert (digest(wal), snapshot(folder)) == start
    assert digest(db) == before


if __name__ == "__main__":
    executable = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="forma-cell-oracle-") as temp:
        check(executable, Path(temp))
    print(f"Python SQLite {sqlite3.sqlite_version}: exact compound PK, five storage classes, redaction, refusals and file digests verified")
