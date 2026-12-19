#!/usr/bin/env python3
"""Independent Python SQLite oracle for a built forma-db strict table sample."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import struct
import subprocess
import tempfile


MAX_ROWS = 16
MAX_COLUMNS = 32
MAX_TEXT_BYTES = 256
MAX_DRAFT_BYTES = 32 * 1024
MAX_FRAME_BYTES = 64 * 1024
OPAQUE = "opaque-sample-fixture-marker"
TABLE = 'Кошка "D\'s"'
NAMES = ['имя «столбца»', 'quote"column', '値', 'nullable', 'binary', 'invalid', 'oversized']
TYPES = ['TEXT', 'INTEGER', 'REAL', 'TEXT', 'BLOB', 'TEXT', 'TEXT']


def quote(name):
    return '"' + name.replace('"', '""') + '"'


def execute(exe, path, *action, input_bytes=None, strict=True):
    argv = [str(exe), *(['--strict-read-only'] if strict else []), str(path), *action]
    return subprocess.run(argv, input=input_bytes, capture_output=True, timeout=7, check=False)


def one_frame(data, maximum):
    assert 0 < len(data) <= maximum and data.endswith(b'\n')
    assert len(data.splitlines()) == 1
    return json.loads(data)


def fingerprint(path):
    info = path.stat()
    return hashlib.sha256(path.read_bytes()).digest(), info.st_mtime_ns, info.st_ctime_ns, info.st_size


def snapshot_state(path):
    # Include any kind of companion, even a dangling link.
    return fingerprint(path), sorted(p.name for p in path.parent.iterdir())


def draft(table, shape):
    return json.dumps(['FORMA-SQLITE-TABLE-SAMPLE', 1, table, shape], ensure_ascii=False).encode()


def call(exe, path, input_bytes, error=None, *, action=('table-sample', '-'), strict=True):
    result = execute(exe, path, *action, input_bytes=input_bytes, strict=strict)
    if error is not None:
        assert result.returncode == 1 and not result.stdout
        assert one_frame(result.stderr, 256) == {
            'format': 'forma-sqlite-table-sample-error', 'version': 1, 'code': error,
        }
        return None
    assert result.returncode == 0 and not result.stderr
    return one_frame(result.stdout, MAX_FRAME_BYTES)


def layout(db, table):
    # a direct PRAGMA with an exact SQL string literal, not a table-valued PRAGMA.
    literal = "'" + table.replace("'", "''") + "'"
    return [[row[1], row[2]] for row in db.execute(f'PRAGMA main.table_xinfo({literal})')]


def typed(kind, value):
    if kind == b'null':
        return {'type': 'null'}
    if kind == b'integer':
        return {'type': 'integer', 'decimal': str(value)}
    if kind == b'real':
        return {'type': 'real', 'ieee754': struct.pack('>d', value).hex()}
    if kind == b'blob':
        return {'type': 'blob', 'bytes': len(value), 'omitted': True}
    assert kind == b'text'
    if len(value) > MAX_TEXT_BYTES:
        return {'type': 'text', 'bytes': len(value), 'omitted': True}
    try:
        return {'type': 'text', 'text': value.decode('utf-8', 'strict')}
    except UnicodeDecodeError:
        return {'type': 'invalid_utf8_text', 'bytes': len(value), 'omitted': True}


def expected(path, table, *, locator='rowid'):
    # Only fixtures this test created in rollback mode are passed to this
    # independent oracle. The CLI itself is tested separately against WALs.
    db = sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)
    try:
        full = layout(db, table)
        cols = [{'name': name, 'declared_type': ty} for name, ty in full]
        db.text_factory = bytes
        names = [quote(name) for name, _ in full]
        fields = ','.join(f'typeof({name}),{name}' for name in names)
        assert locator in {'rowid', '_rowid_', 'oid'}
        rows = db.execute(f'SELECT {fields} FROM main.{quote(table)} ORDER BY {locator} LIMIT ?',
                          (MAX_ROWS + 1,)).fetchall()
        return full, {
            'format': 'forma-sqlite-table-sample', 'version': 1, 'schema': 'main',
            'table': table, 'columns': cols,
            'rows': [[typed(row[i], row[i + 1]) for i in range(0, len(row), 2)]
                     for row in rows[:MAX_ROWS]],
            'truncated': len(rows) > MAX_ROWS,
        }
    finally:
        db.close()


def make_positive(path):
    db = sqlite3.connect(path)
    try:
        columns = ','.join(f'{quote(name)} {ty}' for name, ty in zip(NAMES, TYPES))
        db.execute(f'CREATE TABLE {quote(TABLE)} ({columns})')
        db.execute(f'CREATE INDEX fixture_note ON {quote(TABLE)}({quote(NAMES[0])})')
        db.execute('CREATE VIEW unrelated AS SELECT value FROM missing_synthetic_table')
        row = f'INSERT INTO {quote(TABLE)} VALUES(?, ?, ?, ?, ?, CAST(? AS TEXT), ?)'
        db.execute(row, ('ёж\n猫', -(2**63), 1.5, None, b'', b'\xf0\x80', 'x' * 257))
        db.execute(row, ('Ю', 2**63 - 1, -3.25, 'present', b'\x11\x92\x00', b'valid', '界' * 85 + 'x'))
        db.execute(row, ('large binary marker only', 0, 0.125, None, b'\x02' * 300_000, b'\xff', ''))
        for seq in range(20):
            db.execute(row, (f'row {seq}', seq, 2.5, None, b'\x00', b'ok', 'extra'))
        db.execute('CREATE TABLE empty([with space] TEXT)')
        db.execute('CREATE TABLE shadow_one(_rowid_ TEXT, n INTEGER)')
        db.execute('INSERT INTO shadow_one(rowid, _rowid_, n) VALUES(10, ?, ?), (-7, ?, ?)',
                   ('ten', 10, 'first', -7))
        db.commit()
    finally:
        db.close()


def verify_success(exe, root):
    path = root / (OPAQUE + '-positive.db')
    make_positive(path)
    before = snapshot_state(path)
    # Independently confirm the same names/types currently shown by native v1.
    catalog = execute(exe, path, 'schema', '--catalog-json')
    assert catalog.returncode == 0 and not catalog.stderr
    wire = one_frame(catalog.stdout, 256 * 1024)
    assert set(wire) == {'format', 'version', 'schema', 'tables'}
    assert (wire['format'], wire['version'], wire['schema']) == ('forma-sqlite-catalog', 1, 'main')
    catalog_shapes = {t['name']: [[c['name'], c['declared_type']] for c in t['columns']]
                      for t in wire['tables']}
    assert set(catalog_shapes) == {TABLE, 'empty', 'shadow_one'}
    for table in (TABLE, 'empty', 'shadow_one'):
        shape, report = expected(path, table)
        assert catalog_shapes[table] == shape
        assert call(exe, path, draft(table, shape)) == report
    shape, report = expected(path, TABLE)
    assert report['truncated'] is True and len(report['rows']) == MAX_ROWS
    assert report['rows'][0][1] == {'type': 'integer', 'decimal': str(-(2**63))}
    assert report['rows'][1][1] == {'type': 'integer', 'decimal': str(2**63 - 1)}
    assert report['rows'][0][4] == {'type': 'blob', 'bytes': 0, 'omitted': True}
    assert report['rows'][2][4] == {'type': 'blob', 'bytes': 300_000, 'omitted': True}
    assert report['rows'][1][6]['text'] == '界' * 85 + 'x'
    assert report['rows'][0][0]['text'] == 'ёж\n猫'
    assert report['rows'][0][2]['ieee754'] == '3ff8000000000000'
    assert report['rows'][0][3]['type'] == 'null'
    assert report['rows'][0][5] == {'type': 'invalid_utf8_text', 'bytes': 2, 'omitted': True}
    assert expected(path, 'empty')[1]['truncated'] is False
    assert expected(path, 'shadow_one')[1]['rows'][0][0]['text'] == 'first'
    valid = draft(TABLE, shape)
    call(exe, path, valid, 'invalid_arguments', strict=False)
    call(exe, path, valid, 'invalid_arguments', action=('table-sample', TABLE))
    call(exe, path, valid, 'invalid_arguments', action=('table-sample', '-', OPAQUE))
    call(exe, path, valid + b' {}', 'invalid_arguments')
    call(exe, path, draft(TABLE, [[shape[0][0], 'INTEGER'], *shape[1:]]), 'selection_mismatch')
    call(exe, path, draft(TABLE, shape[:-1]), 'selection_mismatch')
    call(exe, path, draft(TABLE, list(reversed(shape))), 'selection_mismatch')
    call(exe, path, draft(TABLE.lower(), shape), 'unsupported_table')
    call(exe, path, draft(TABLE, shape + [[shape[0][0], 'TEXT']]), 'invalid_arguments')
    padded = valid + b' ' * (MAX_DRAFT_BYTES - len(valid))
    assert call(exe, path, padded) == report
    call(exe, path, padded + b' ', 'limits_exceeded')
    assert snapshot_state(path) == before


def expected_shape(db_path, table):
    db = sqlite3.connect(db_path.as_uri() + '?mode=ro', uri=True)
    try:
        return layout(db, table)
    finally:
        db.close()


def write_fixture(root, name, statements):
    path = root / (name + '.db')
    db = sqlite3.connect(path)
    try:
        db.executescript(statements)
    finally:
        db.close()
    return path


def verify_unsupported(exe, root):
    path = write_fixture(root, 'unsupported', '''
        CREATE TABLE no_rowid (id INTEGER PRIMARY KEY, note TEXT) WITHOUT ROWID;
        CREATE TABLE "no_rowid ' composite" (part TEXT, ordinal INTEGER,
            PRIMARY KEY(part, ordinal)) WITHOUT ROWID;
        CREATE TABLE shadowed (rowid TEXT, _rowid_ TEXT, oid TEXT);
        CREATE TABLE generated (base INTEGER, calculated INTEGER AS (base + 1));
        CREATE VIEW ignored AS SELECT note FROM no_rowid;
    ''')
    before = snapshot_state(path)
    for table in ('no_rowid', "no_rowid ' composite", 'shadowed', 'generated', 'ignored'):
        call(exe, path, draft(table, expected_shape(path, table)), 'unsupported_table')
    assert snapshot_state(path) == before

    path = write_fixture(root, 'utf16', '''
        PRAGMA encoding = 'UTF-16le'; CREATE TABLE fixture (value TEXT);
        INSERT INTO fixture VALUES ('test');
    ''')
    before = snapshot_state(path)
    call(exe, path, draft('fixture', expected_shape(path, 'fixture')), 'unsupported_encoding')
    assert snapshot_state(path) == before

    path = root / 'virtual.db'
    db = sqlite3.connect(path)
    try:
        # Do not silently drop this check if the oracle build has no FTS5.
        db.executescript('CREATE VIRTUAL TABLE virtual_fixture USING fts5(note); CREATE TABLE real_table(c TEXT);')
    finally:
        db.close()
    before = snapshot_state(path)
    call(exe, path, draft('real_table', [['c', 'TEXT']]), 'unsupported_virtual_database')
    assert snapshot_state(path) == before


def verify_bounds(exe, root):
    path = root / 'limits.db'
    db = sqlite3.connect(path)
    try:
        for table, count in (('wire_limit', MAX_COLUMNS), ('wide', MAX_COLUMNS + 1)):
            schema = ','.join(f'c{i} TEXT' for i in range(count))
            db.execute(f'CREATE TABLE {table} ({schema})')
        placeholders = ','.join('?' for _ in range(MAX_COLUMNS))
        db.executemany(f'INSERT INTO wire_limit VALUES({placeholders})',
                       [('\x01' * MAX_TEXT_BYTES,) * MAX_COLUMNS] * MAX_ROWS)
        db.commit()
    finally:
        db.close()
    before = snapshot_state(path)
    call(exe, path, draft('wire_limit', expected_shape(path, 'wire_limit')), 'limits_exceeded')
    call(exe, path, draft('wide', expected_shape(path, 'wide')), 'limits_exceeded')
    call(exe, path, draft('wide', [['c0', 'TEXT']]), 'limits_exceeded')
    assert snapshot_state(path) == before


def verify_sources(exe, root):
    request = draft('fixture', [['value', 'TEXT']])
    bad = root / (OPAQUE + '-not-a-db')
    bad.write_bytes(b'not a database; synthetic specimen')
    before = snapshot_state(bad)
    call(exe, bad, request, 'unsupported_header')
    assert snapshot_state(bad) == before
    path = write_fixture(root, 'safe', "CREATE TABLE fixture(value TEXT); INSERT INTO fixture VALUES('safe');")
    if os.name == 'posix':
        alias = root / (OPAQUE + '-alias.db')
        alias.symlink_to(path)
        before = snapshot_state(path)
        call(exe, alias, request, 'invalid_source')
        assert snapshot_state(path) == before
    journal = path.with_name(path.name + '-journal')
    journal.write_bytes(b'synthetic companion; do not read or remove')
    before = snapshot_state(path)
    side = fingerprint(journal)
    call(exe, path, request, 'journal_companions')
    assert snapshot_state(path) == before and fingerprint(journal) == side

    wal = root / 'clean-wal.db'
    db = sqlite3.connect(wal)
    try:
        assert db.execute('PRAGMA journal_mode=WAL').fetchone()[0].lower() == 'wal'
        db.executescript("CREATE TABLE fixture(value TEXT); INSERT INTO fixture VALUES('never sampled');")
        before = snapshot_state(wal)
        active_file = wal.with_name(wal.name + '-wal')
        active = fingerprint(active_file)
        call(exe, wal, request, 'wal_with_companions')
        assert snapshot_state(wal) == before and fingerprint(active_file) == active
    finally:
        db.close()
    assert not any(wal.with_name(wal.name + tail).exists() for tail in ('-wal', '-shm'))
    before = snapshot_state(wal)
    call(exe, wal, request, 'wal_missing_companions')
    assert snapshot_state(wal) == before


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    binary = parser.parse_args().binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='forma-strict-row-sample-') as td:
        root = Path(td).resolve()
        verify_success(binary, root)
        verify_unsupported(binary, root)
        verify_bounds(binary, root)
        verify_sources(binary, root)
    print('PASS: actual strict row-sample CLI vs Python SQLite; exact types/order, bounded markers, '
          'catalog shape/typed refusals, preserved source bytes/metadata/file list.')
