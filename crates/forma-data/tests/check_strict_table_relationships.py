#!/usr/bin/env python3
"""Independent Python SQLite oracle for the real strict metadata CLI."""

import argparse
from contextlib import closing, contextmanager
import ctypes
import json
import os
from pathlib import Path
import sqlite3
import struct
import subprocess
import sys
import tempfile

from check_strict_table_sample import fingerprint, one_frame, quote, snapshot_state


TABLE = 'Ключи "D\'s" 表'
INDEX = 'a "nested" \'索引\''
PARENT = 'Связи "родитель\' 关系"'
MISSING = 'unopened-synthetic-target.sqlite'
MARKERS = ('opaque-fixture-file', 'fixture-hidden-default', 'fixture-hidden-predicate',
           'fixture-hidden-expression', 'fixture-hidden-trigger', 'fixture-hidden-data')
TAG = 'FORMA-SQLITE-TABLE-RELATIONSHIPS'
FORMAT = 'forma-sqlite-strict-table-relationships'


def make_fixture(path):
    with closing(sqlite3.connect(path)) as db, db:
        db.executescript(f'''
            PRAGMA foreign_keys=OFF;
            CREATE TABLE {quote(PARENT)}("a'к" INTEGER, "b""л" TEXT,
                PRIMARY KEY("a'к", "b""л")) WITHOUT ROWID;
            CREATE TABLE {quote(TABLE)}(id INTEGER PRIMARY KEY, "x'名" INTEGER, "y""表" TEXT,
                note TEXT DEFAULT '{MARKERS[1]}', indirect INTEGER, tree INTEGER,
                UNIQUE(note, "y""表"),
                FOREIGN KEY("x'名", "y""表") REFERENCES {quote(PARENT)}("a'к", "b""л")
                    ON UPDATE CASCADE ON DELETE SET NULL,
                FOREIGN KEY(indirect) REFERENCES {quote(MISSING)} ON UPDATE RESTRICT,
                FOREIGN KEY(tree) REFERENCES {quote(TABLE)}(id) ON DELETE CASCADE);
            CREATE UNIQUE INDEX {quote(INDEX)} ON {quote(TABLE)}("x'名" DESC, note COLLATE NOCASE);
            CREATE INDEX "expression and filter" ON {quote(TABLE)}(lower(note) || '{MARKERS[3]}', "y""表")
                WHERE note <> '{MARKERS[2]}';
            CREATE TABLE empty(x INTEGER);
            CREATE VIEW unresolved AS SELECT value FROM nonexistent;
            CREATE TABLE pragma_index_list(name TEXT, origin TEXT);
            INSERT INTO pragma_index_list VALUES ('spoofed_fixture_name', 'c');
            CREATE TRIGGER dont_run AFTER UPDATE ON empty BEGIN SELECT '{MARKERS[4]}'; END;
        ''')
        db.execute(f'INSERT INTO {quote(TABLE)}(id,note) VALUES(?,?)', (1, MARKERS[5]))


def pragma(db, kind, value):
    assert kind in {'table_xinfo', 'index_list', 'index_xinfo', 'foreign_key_list'}
    argument, = db.execute('SELECT quote(?)', (value,)).fetchone()
    return db.execute(f'PRAGMA main.{kind}({argument})').fetchall()


def oracle(path, table):
    with closing(sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)) as db:
        cols = [{'name': field[1], 'declared_type': field[2]}
                for field in pragma(db, 'table_xinfo', table)]
        origin = {'c': 'create_index', 'u': 'unique_constraint', 'pk': 'primary_key'}
        indexes = []
        for _, name, unique, type_code, partial in sorted(pragma(db, 'index_list', table), key=lambda row: row[1].encode()):
            terms = [dict(position=seq, kind={-1:'rowid', -2:'expression'}.get(cid,'column'),
                          column_id=cid, name=column, descending=bool(desc), collation=collation, key=bool(key))
                     for seq, cid, column, desc, collation, key in sorted(pragma(db, 'index_xinfo', name))]
            indexes.append(dict(name=name, origin=origin[type_code], unique=bool(unique), partial=bool(partial), terms=terms))
        links = {}
        for id_, seq, reference, source, target, update, delete, match in sorted(pragma(db, 'foreign_key_list', table)):
            if id_ not in links:
                links[id_] = dict(id=id_, references_table=reference, on_update=update, on_delete=delete, match=match, columns=[])
            links[id_]['columns'].append({'position': seq, 'from': source, 'to': target})
    return dict(format=FORMAT, version=1, schema='main', table=table, columns=cols,
                indexes=indexes, foreign_keys=list(links.values()))


def draft(table, cols):
    return json.dumps([TAG, 1, table, [[c['name'], c['declared_type']] for c in cols]], ensure_ascii=False).encode()


def call(binary, path, body, error=None, *, extra=(), strict=True, marker='-'):
    args = [str(binary), *(['--strict-read-only'] if strict else []), str(path), 'table-relationships', marker, *extra]
    result = subprocess.run(args, input=body, capture_output=True, timeout=7, check=False)
    for value in (*MARKERS, str(path), 'spoofed_fixture_name'):
        assert value.encode() not in result.stdout + result.stderr
    if error is not None:
        assert result.returncode == 1 and not result.stdout
        assert one_frame(result.stderr, 1024) == {'format': FORMAT + '-error', 'version': 1, 'code': error}
        return None, None
    assert result.returncode == 0 and not result.stderr, (result.returncode, result.stderr)
    return one_frame(result.stdout, 64 * 1024), result.stdout


@contextmanager
def watch_linux(path):
    # On Linux independently detect *opens*, not just write/mtime changes.
    if sys.platform != 'linux':
        yield None
        return
    libc = ctypes.CDLL(None, use_errno=True)
    fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    assert fd >= 0, ctypes.get_errno()
    try:
        target = libc.inotify_add_watch(fd, os.fsencode(path), 0x20)
        assert target >= 0, ctypes.get_errno()

        def opened():
            try:
                raw = os.read(fd, 16 * 1024)
            except BlockingIOError:
                return False
            offset = 0
            while offset < len(raw):
                watch, mask, _, name_bytes = struct.unpack_from('=iIII', raw, offset)
                offset += 16 + name_bytes
                if watch == target and mask & 0x20:
                    return True
            return False

        yield opened
    finally:
        os.close(fd)


def verify(binary, folder):
    path = folder / (MARKERS[0] + '.sqlite')
    make_fixture(path)
    absent_reference = folder / MISSING
    absent_reference.write_bytes(b'neighbor not a database')
    before = snapshot_state(path), fingerprint(absent_reference)
    for table in (TABLE, PARENT, 'empty'):
        expected = oracle(path, table)
        body = draft(table, expected['columns'])
        with watch_linux(absent_reference) as opened:
            actual, wire = call(binary, path, body)
            assert actual == expected and call(binary, path, body)[1] == wire
            if opened is not None:
                assert not opened(), 'the same-named neighbor must never be opened'
                assert absent_reference.read_bytes() == b'neighbor not a database'
                assert opened(), 'inotify positive open control'
        if table == 'empty':
            assert not actual['indexes'] and not actual['foreign_keys']
        if table == TABLE:
            full, named = body, expected['columns']
            assert actual['indexes'][0]['name'] == INDEX
            assert actual['indexes'][0]['unique'] and actual['indexes'][0]['terms'][0]['descending']
            assert any(i['partial'] and i['terms'][0]['kind'] == 'expression' for i in actual['indexes'])
            links = {f['references_table']: f for f in actual['foreign_keys']}
            assert len(links[PARENT]['columns']) == 2 and links[PARENT]['on_delete'] == 'SET NULL'
            assert links[MISSING]['columns'][0]['to'] is None and links[TABLE]['on_delete'] == 'CASCADE'
        if table == PARENT:
            assert actual['indexes'][0]['origin'] == 'primary_key'
    for table in ['unresolved', TABLE.lower(), MARKERS[0]]:
        call(binary, path, draft(table, named), 'selection_mismatch')
    for altered in [named[:-1], list(reversed(named)), named + [{'name':'wrong', 'declared_type':'INT'}]]:
        call(binary, path, draft(TABLE, altered), 'selection_mismatch')
    for body in [full + b' {}', b'{"fallback":true}', b'["' + TAG.encode() + b'",1,"a",[["a",""],["A",""]]]']:
        call(binary, path, body, 'invalid_arguments')
    call(binary, path, full, 'invalid_arguments', strict=False)
    call(binary, path, full, 'invalid_arguments', marker=MARKERS[0])
    call(binary, path, full, 'invalid_arguments', extra=(MARKERS[0],))
    padded = full + b' ' * (32768 - len(full))
    assert call(binary, path, padded)[0] == oracle(path, TABLE)
    call(binary, path, padded + b' ', 'limits_exceeded')
    assert (snapshot_state(path), fingerprint(absent_reference)) == before

    # Refusals must not bypass the strict opener or emit a partial frame.
    journal = path.with_name(path.name + '-journal')
    journal.write_bytes(b'synthetic companion')
    with_journal = snapshot_state(path), fingerprint(journal)
    call(binary, path, full, 'journal_companions')
    assert (snapshot_state(path), fingerprint(journal)) == with_journal
    journal.unlink()
    wal = folder / 'wal.sqlite'
    with closing(sqlite3.connect(wal)) as writer:
        assert writer.execute('PRAGMA journal_mode=WAL').fetchone()[0] == 'wal'
        writer.execute('CREATE TABLE empty(x INTEGER)')
        writer.commit()
        wal_log = wal.with_name(wal.name + '-wal')
        state = snapshot_state(wal), fingerprint(wal_log)
        call(binary, wal, draft('empty', oracle(path, 'empty')['columns']), 'wal_with_companions')
        assert (snapshot_state(wal), fingerprint(wal_log)) == state
    state = snapshot_state(wal)
    call(binary, wal, full, 'wal_missing_companions')
    assert snapshot_state(wal) == state

    virtual = folder / 'virtual.sqlite'
    with closing(sqlite3.connect(virtual)) as writer:
        writer.executescript('CREATE TABLE empty(x INTEGER); CREATE VIRTUAL TABLE docs USING fts5(entry);')
    state = snapshot_state(virtual)
    call(binary, virtual, full, 'unsupported_virtual_database')
    assert snapshot_state(virtual) == state

    bounded = folder / 'large.sqlite'
    for unit in ('bytes', 'rows'):
        with closing(sqlite3.connect(bounded)) as writer, writer:
            writer.execute('CREATE TABLE bounded(a,b,c,d,e)')
            for i in range(165):
                name = (f'fixture_{i}_' + 'x'*640) if unit == 'bytes' else f'fixture_{i}'
                cols = 'a' if unit == 'bytes' else 'a,b,c,d,e'
                writer.execute(f'CREATE INDEX {quote(name)} ON bounded({cols})')
        state = snapshot_state(bounded)
        full = draft('bounded', [{'name': c, 'declared_type': ''} for c in 'abcde'])
        call(binary, bounded, full, 'limits_exceeded')
        assert snapshot_state(bounded) == state
        bounded.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='forma-strict-relationships-test-') as name:
        verify(args.binary.resolve(strict=True), Path(name).resolve(strict=True))
    print(f'PASS: strict relationship worker vs Python SQLite {sqlite3.sqlite_version}: exact indexes/foreign keys, limits, strict refusal and unchanged snapshots')


if __name__ == '__main__':
    main()
