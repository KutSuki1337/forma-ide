#!/usr/bin/env python3
"""Synthetic SQLite CLI query plans compared with Python's independent SQLite."""

import argparse
import json
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path


TABLE = '"таблица заметок"'
KEY_INDEX = "индекс_дата"
LIKE_INDEX = "индекс_тег"


def verify(binary):
    with tempfile.TemporaryDirectory(prefix="forma-plan-") as temp:
        base = Path(temp)
        path = base / "планы.sqlite"
        with closing(sqlite3.connect(path)) as db, db:
            db.executescript(f'''CREATE TABLE {TABLE}(moment INTEGER, tag TEXT, note TEXT);
                CREATE INDEX "{KEY_INDEX}" ON {TABLE}(moment);
                CREATE INDEX "{LIKE_INDEX}" ON {TABLE}(tag COLLATE NOCASE);
                PRAGMA user_version=11;''')
            db.executemany(f"INSERT INTO {TABLE} VALUES(?,?,?)", [(i, f"Tag {i}", "local synthetic") for i in range(120)])
        pristine = path.read_bytes()

        def cli(sql, *args, ok=True, stdin=False):
            cmd = [str(binary), str(path), "explain", "-" if stdin else sql, *args]
            result = subprocess.run(cmd, input=sql.encode('utf-8') if stdin else None,
                                    capture_output=True, timeout=10)
            assert (result.returncode == 0) == ok, (result.stderr, result.returncode)
            if not ok:
                assert not result.stdout
                return result.stderr.decode('utf-8')
            document = json.loads(result.stdout)
            assert document['format'] == 'forma-sqlite-query-plan' and document['version'] == 1
            for row in document['nodes']:
                assert set(row) == {'id', 'parent', 'auxiliary', 'detail'}
                assert all(isinstance(row[k], int) for k in ('id', 'parent', 'auxiliary'))
                assert isinstance(row['detail'], str)
            return document, result.stdout

        def independent(db, sql, params=()):
            return db.execute('EXPLAIN QUERY PLAN ' + sql, params).fetchall()

        def compare(native, observed):
            observed_nodes = observed['nodes']
            if observed['sqlite_version'] == sqlite3.sqlite_version:
                assert [(d['id'], d['parent'], d['auxiliary'], d['detail']) for d in observed_nodes] == native
            else:
                # Display details/ids may vary across SQLite releases; compare
                # independent scan/search properties in the cases below.
                assert bool(observed_nodes) == bool(native)

        indexed = f"SELECT note FROM {TABLE} WHERE moment = ?1"
        scanned = f"SELECT note FROM {TABLE} NOT INDEXED WHERE note = ?1"
        like = f"SELECT note FROM {TABLE} WHERE tag LIKE ?1"
        explosive = 'SELECT abs(-9223372036854775808)'
        with closing(sqlite3.connect(path.resolve().as_uri() + '?mode=ro', uri=True)) as db:
            for sql, bind, cli_bind, index_name, kind in (
                (indexed, 73, 'i:73', KEY_INDEX, 'SEARCH'),
                (scanned, 'local synthetic', 't:local synthetic', None, 'SCAN'),
                (like, 'Tag 1%', 't:Tag 1%', LIKE_INDEX, 'SEARCH'),
                (like, '%Tag 1', 't:%Tag 1', None, 'SCAN'),
            ):
                native = independent(db, sql, (bind,))
                observed, _ = cli(sql, '--param', cli_bind, stdin=True)
                compare(native, observed)
                assert any(row[-1].startswith(kind) for row in native)
                detail = observed['nodes'][0]['detail']
                assert detail.startswith(kind) and 'таблица заметок' in detail
                if index_name:
                    assert index_name in detail and index_name in native[0][-1]
                assert not observed['truncated']
            # SQLite itself proves that stepping the real SELECT would fail.
            try:
                db.execute(explosive).fetchone()
            except sqlite3.OperationalError:
                pass
            else:
                raise AssertionError('test query did not error during real execution')
            compare(independent(db, explosive), cli(explosive)[0])
            never_ending = 'WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n) SELECT sum(i) FROM n'
            recursive, _ = cli(never_ending)
            compare(independent(db, never_ending), recursive)
            assert any(row['parent'] != 0 for row in recursive['nodes'])

        injected = "t:'; DELETE FROM \"таблица заметок\"; --"
        cli(indexed, '--param', injected)
        cli('SELECT ?1,?2,?3', '--param', 'null', '--param', 'r:0.125', '--param', 'b:00FF')
        for sql, args in [
            (indexed, ()),
            (indexed, ('--param', 'i:1', '--param', 'i:2')),
            ('SELECT ?65', ()),
            ('SELECT ?1', ('--param', 'r:NaN')),
            ('SELECT ?1', ('--param', 'b:illegal')),
            (f'UPDATE {TABLE} SET note = "changed" RETURNING note', ()),
            (f'WITH tmp AS (SELECT 1) DELETE FROM {TABLE}', ()),
            ('PRAGMA user_version=19', ()),
            ('SELECT 1; SELECT 2', ()),
            (f'SELECT 1; DROP TABLE {TABLE}', ()),
            (f"VACUUM INTO '{(base / 'never-created.sqlite').as_posix()}'", ()),
            ('EXPLAIN SELECT 1', ()),
            ('SELECT 1', ('--limit', '129')),
            ('SELECT 1', ('--max-bytes', '127')),
            ('SELECT 1', ('--timeout-ms', '3001')),
        ]:
            cli(sql, *args, ok=False)
        assert 'synthetic_input_marker' not in cli('SELECT * FROM synthetic_input_marker', ok=False)
        assert not (base / 'never-created.sqlite').exists()
        # Shorter than the SQL input cap, but exceeds the generated-program cap.
        large_in = f"SELECT note FROM {TABLE} WHERE moment IN ({','.join(map(str, range(12_000)))})"
        assert len(large_in.encode('utf-8')) < 64 * 1024
        assert 'limit' in cli(large_in, ok=False, stdin=True)
        assert '64 KiB' in cli('SELECT 1 /* ' + 'x' * (64 * 1024) + '*/', ok=False, stdin=True)
        full = 'SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4'
        complete, _ = cli(full)
        row_limit, _ = cli(full, '--limit', '2')
        byte_limit, json_bytes = cli(full, '--max-bytes', '256')
        assert row_limit['truncated'] and row_limit['nodes'] == complete['nodes'][:2]
        assert byte_limit['truncated'] and len(json_bytes) <= 256
        assert byte_limit['nodes'] == complete['nodes'][:len(byte_limit['nodes'])]
        assert path.read_bytes() == pristine
        with closing(sqlite3.connect(path)) as db:
            assert db.execute('PRAGMA user_version').fetchone() == (11,)
            assert db.execute(f'SELECT count(*) FROM {TABLE}').fetchone() == (120,)
        print(f"PASS: actual CLI plan vs Python SQLite {sqlite3.sqlite_version}; index/scan/Unicode/bound replanning; no query execution or writes; protected single statement and bounded JSON")


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    verify(parser.parse_args().binary.resolve(strict=True))
