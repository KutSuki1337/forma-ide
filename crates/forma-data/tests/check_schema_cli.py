#!/usr/bin/env python3
"""Verify actual forma-db schema compare, reviewed apply, and complete rollback."""

import argparse
import os
import re
import sqlite3
import subprocess
import tempfile
from pathlib import Path


BASE = "CREATE TABLE notes(id INTEGER PRIMARY KEY, title TEXT);"
DESIRED = """
CREATE TABLE notes(id INTEGER PRIMARY KEY, title TEXT, memo TEXT);
CREATE TABLE logs(id INTEGER PRIMARY KEY, event TEXT NOT NULL);
CREATE UNIQUE INDEX notes_title ON notes(title COLLATE NOCASE DESC);
CREATE INDEX log_event ON logs(event);
INSERT INTO logs VALUES(5, 'reference only');
"""
ROWS = [(-(2**63), 'Ош · 北京 · 🦀'), (2**63 - 1, None)]


def create(path, ddl, rows=None):
    with sqlite3.connect(path) as database:
        database.executescript(ddl)
        if rows is not None:
            database.executemany("INSERT INTO notes VALUES(?, ?)", rows)


def schema(path):
    with sqlite3.connect(path.resolve().as_uri() + '?mode=ro', uri=True) as db:
        tables = {r[0] for r in db.execute("SELECT name FROM sqlite_schema WHERE type='table'")}
        cols = db.execute("SELECT name,type,\"notnull\",pk FROM pragma_table_xinfo('notes') ORDER BY cid").fetchall()
        keys = db.execute("SELECT name,\"desc\",coll FROM pragma_index_xinfo('notes_title') WHERE key=1").fetchall()
        rows = db.execute("SELECT id,title FROM notes ORDER BY id").fetchall()
        return tables, cols, keys, rows


def review(binary, target, reference, accept):
    """Use a real local pseudo-terminal, not shell automation or stdin consent."""
    import errno
    import pty
    import select
    import time
    import tty

    master, slave = pty.openpty()
    tty.setraw(slave)
    child = subprocess.Popen([str(binary), str(target), "apply-schema", str(reference)], stdin=slave, stdout=slave, stderr=slave, close_fds=True)
    os.close(slave)
    received = bytearray()
    entered = False
    try:
        end = time.monotonic() + 8
        while time.monotonic() < end:
            if not select.select([master], [], [], max(0, end-time.monotonic()))[0]:
                break
            try:
                chunk = os.read(master, 16384)
            except OSError as exc:
                if exc.errno == errno.EIO:
                    break
                raise
            if not chunk:
                break
            received.extend(chunk)
            if not entered:
                match = re.search(rb"typing: (apply [0-9a-f]{32})\n", received)
                if match:
                    os.write(master, (match.group(1) if accept else b"decline") + b"\n")
                    entered = True
        assert entered, received.decode('utf-8', 'replace')
        code = child.wait(timeout=2)
        return code, received.decode('utf-8')
    finally:
        os.close(master)
        if child.poll() is None:
            child.kill()
            child.wait(timeout=2)


def verify(binary):
    binary = binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="forma-schema-check-") as temp:
        root = Path(temp)
        target, ref, duplicate = (root / n for n in ('target.sqlite', 'reference.sqlite', 'duplicates.sqlite'))
        create(target, BASE, ROWS)
        create(ref, DESIRED)
        create(duplicate, BASE, [(0, 'same'), (1, 'SAME')])
        baseline = schema(target)
        duplicate_baseline = schema(duplicate)
        ref_bytes = ref.read_bytes()

        def run(path, op, other, success=True):
            result = subprocess.run([str(binary), str(path), op, str(other)], encoding='utf-8', capture_output=True, input='not an interactive approval\n', timeout=8)
            assert (result.returncode == 0) == success, (op, result.stderr, result.stdout)
            return result

        raw = run(target, 'compare-schema', ref).stdout
        assert '+ table "logs"' in raw and '+ column "notes"."memo": TEXT affinity' in raw and '+ index "notes"."notes_title": unique' in raw
        plan = run(target, 'plan-schema', ref).stdout
        assert 'ALTER TABLE' in plan and '4 forward steps' in plan and 'CREATE UNIQUE INDEX' in plan
        assert 'rolled back; statements=4' in run(target, 'validate-schema', ref).stdout
        assert schema(target) == baseline and ref.read_bytes() == ref_bytes
        assert 'requires a local interactive terminal' in run(target, 'apply-schema', ref, success=False).stderr
        assert schema(target) == baseline
        assert 'SQLite rejected schema operation' in run(duplicate, 'validate-schema', ref, success=False).stderr
        assert schema(duplicate) == duplicate_baseline

        if os.name == 'posix':
            assert review(binary, target, ref, False)[0] != 0 and schema(target) == baseline
            code, output = review(binary, duplicate, ref, True)
            assert code != 0 and 'raw SQL and row values withheld' in output and schema(duplicate) == duplicate_baseline
            code, output = review(binary, target, ref, True)
            assert code == 0 and 'applied; statements=4' in output, output
            tables, columns, keys, rows = schema(target)
            assert tables == {'notes', 'logs'} and columns[-1] == ('memo', 'TEXT', 0, 0) and keys == [('title', 1, 'NOCASE')] and rows == ROWS
            with sqlite3.connect(target) as db:
                assert db.execute('SELECT memo FROM notes').fetchall() == [(None,), (None,)]
                assert db.execute('SELECT event FROM logs').fetchall() == []
            assert 'no migration needed' in run(target, 'plan-schema', ref).stdout
            assert 'no schema differences' in run(target, 'compare-schema', ref).stdout
            assert ref.read_bytes() == ref_bytes

        blocker = root / 'unsupported.sqlite'
        create(blocker, "CREATE TABLE notes(id INTEGER PRIMARY KEY, title INTEGER NOT NULL DEFAULT 'local fixture value' CHECK(title>0));")
        denied = run(target, 'plan-schema', blocker).stdout
        assert 'blocked; no part will be run' in denied and 'TEXT -> INTEGER' in denied and 'NOT NULL' in denied
        assert 'local fixture value' not in denied and 'title>0' not in denied
        print(f"PASS: real CLI/schema compare/transaction validation/rollback with independent SQLite {sqlite3.sqlite_version}" + ("; PTY rejection/approval and data preserved" if os.name == 'posix' else " (interactive apply not exercised)"))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    verify(parser.parse_args().binary)
