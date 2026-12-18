#!/usr/bin/env python3
"""Independent SQLite oracle for forma-db browse: exact values, cursors and explicit omissions."""

import argparse
import json
import sqlite3
import struct
import subprocess
import tempfile
from pathlib import Path


TABLE = 'данные "quoted"'
IDENT = '"данные ""quoted"""'
DDL = f"""CREATE TABLE {IDENT}(id INTEGER PRIMARY KEY, "text, column" VARCHAR(40) NOT NULL,
    val, raw BLOB, note TEXT DEFAULT 'ordinary synthetic default', fp REAL);"""


def verify(binary):
    binary = binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='forma-browse-check-') as tmp:
        d = Path(tmp)
        path = d / 'таблица.sqlite'
        other = d / 'elsewhere.sqlite'
        db = sqlite3.connect(path)
        try:
            db.executescript(DDL)
            db.execute(f'CREATE VIEW alias AS SELECT * FROM {IDENT}')
            db.executemany(f'INSERT INTO {IDENT} VALUES(?,?,?,?,CAST(? AS TEXT),?)', [
                (-(2**63), 'Ош · 北京 · 🦀', None, b'\x00\xff', b'\xff\x00', 1.2345678901234567),
                (0, 'quoted, "tab"\t\n', 0, b'', b'abc\x00def', -0.0),
                (2**63 - 1, '', 'not NULL', sqlite3.Binary(b'\x01' * 3_000_000), b'', float('inf')),
            ])
            db.commit()
            separate = sqlite3.connect(other)
            try:
                db.backup(separate)
            finally:
                separate.close()
            original = path.read_bytes()

            def run(db_path, table, *args, ok=True):
                out = subprocess.run([str(binary), str(db_path), 'browse', table, *args], capture_output=True, encoding='utf-8', timeout=12)
                assert (out.returncode == 0) == ok, (table, out.stderr)
                if ok:
                    assert 'ordinary synthetic default' not in out.stdout
                    assert len(out.stdout.encode('utf-8')) <= 2 * 1024 * 1024 + 1
                    return json.loads(out.stdout)
                assert not out.stdout, 'unstable or invalid page must not be emitted'
                return out.stderr

            assert not list(d.glob('*.json'))
            expected = db.execute(f'SELECT id,"text, column",val,typeof(raw),octet_length(raw),hex(note),fp FROM {IDENT} ORDER BY id').fetchall()
            seen = []
            view = run(path, TABLE, '--limit', '1')
            first_cursor = view['next_cursor']
            assert view['format'] == 'forma.sqlite.browse/1'
            assert view['schema']['columns'][1] == {'name':'text, column','declared_type':'VARCHAR(40)','affinity':'TEXT','not_null':True,'primary_key_position':0,'has_default':False}
            assert view['schema']['columns'][2]['affinity'] == 'BLOB' and view['schema']['columns'][4]['has_default']
            for i, record in enumerate(expected):
                if i:
                    view = run(path, TABLE, '--limit', '1', '--after', view['next_cursor'])
                (row,) = view['rows']
                integer, text, mixed, _, total_bytes, note_hex, fp = record
                assert row['rowid'] == str(integer)
                cells = row['cells']
                assert cells[0] == {'type':'integer', 'decimal':str(integer)}
                assert cells[1] == {'type':'text', 'text':text}
                assert cells[2] == ({'type':'null'} if mixed is None else {'type':'integer','decimal':str(mixed)} if isinstance(mixed,int) else {'type':'text','text':mixed})
                assert cells[3] == ([{'type':'blob','hex':'00ff'}, {'type':'blob','hex':''}, {'type':'blob','bytes':total_bytes,'omitted':True}][i])
                raw_note = bytes.fromhex(note_hex)
                assert cells[4] == ({'type':'invalid_utf8_text','hex':note_hex.lower()} if i == 0 else {'type':'text','text':raw_note.decode()})
                assert cells[5] == {'type':'real','ieee754':struct.pack('>d', fp).hex()}
                seen.append(int(row['rowid']))
            assert not view['next_cursor'] and seen == [-(2**63), 0, 2**63-1]
            assert path.read_bytes() == original
            assert 'different' in run(other, TABLE, '--after', first_cursor, ok=False)
            assert 'invalid browse cursor' in run(path, TABLE, '--after', first_cursor[:-1] + ('1' if first_cursor[-1] == '0' else '0'), ok=False)
            assert 'eligible ordinary' in run(path, 'alias', ok=False)
            assert 'eligible ordinary' in run(path, 'missing; SELECT * FROM sqlite_schema', ok=False)
            assert path.read_bytes() == original and sorted(x.name for x in d.iterdir()) == sorted([path.name, other.name])
            db.execute(f'UPDATE {IDENT} SET val=? WHERE id=?', ('changed',0))
            db.commit()
            updated = path.read_bytes()
            assert 'database may have changed' in run(path, TABLE, '--after', first_cursor, ok=False)
            assert run(path, TABLE, '--limit', '1')['rows'][0]['rowid'] == str(-(2**63))
            assert path.read_bytes() == updated

            # Cross-process WAL page token invalidates after another commit;
            # browsing a WAL database does not checkpoint or change the data bytes.
            assert db.execute('PRAGMA journal_mode=WAL').fetchone() == ('wal',)
            db.execute('PRAGMA wal_autocheckpoint=0')
            db.execute(f'UPDATE {IDENT} SET val=? WHERE id=?', ('wal revision',0))
            db.commit()
            wal = Path(str(path) + '-wal')
            files = path.read_bytes(), wal.read_bytes()
            start = run(path, TABLE, '--limit', '1')
            following = run(path, TABLE, '--limit', '1', '--after', start['next_cursor'])
            assert following['rows'][0]['cells'][2] == {'type':'text','text':'wal revision'}
            assert (path.read_bytes(),wal.read_bytes()) == files
            db.execute(f'UPDATE {IDENT} SET val=? WHERE id=?', ('new WAL revision',0))
            db.commit()
            assert 'database may have changed' in run(path, TABLE, '--after', start['next_cursor'], ok=False)
        finally:
            db.close()
        print(f'PASS: CLI read-only SQLite view vs independent sqlite3 {sqlite3.sqlite_version}; affinity, exact tags/bits, huge BLOB omission, signed keyset cursor, WAL/revision guards and no stored results')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    verify(parser.parse_args().binary)
