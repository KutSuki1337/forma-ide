#!/usr/bin/env python3
"""Independent Python SQLite acceptance of forma-db preview-select templates."""

import argparse
import copy
import hashlib
import json
import sqlite3
import struct
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path


TABLE = 'данные "документ" и \'кавычки\''
SCORE = 'рейтинг "тест"'
MARKER = "приватная synthetic-проверка '?1; DELETE FROM table_named_marker; --"
MIN_INT, MAX_INT = -(2**63), 2**63 - 1


def ident(name):
    return '"' + name.replace('"', '""') + '"'


def draft(table, projection, filters=(), order=(), limit=3):
    return ['FORMA-SQLITE-SELECT', 1, table, projection, list(filters), list(order), limit]


def native_bindings(request):
    expected = []
    for term in request[4]:
        if len(term) == 2:
            continue
        label, value = term[2]
        if label == 'text':
            bound = value
        elif label == 'integer':
            bound = int(value)
        elif label == 'blob':
            bound = bytes.fromhex(value)
        elif label == 'real':
            bound, = struct.unpack('>d', bytes.fromhex(value))
        else:
            raise AssertionError('unsupported independent Python binding type')
        expected.append(bound)
    return expected + [request[6]]


def verify(binary):
    with tempfile.TemporaryDirectory(prefix='forma-select-preview-') as tmp:
        db_path = Path(tmp) / 'конструктор.sqlite'
        name, score = ident(TABLE), ident(SCORE)
        with closing(sqlite3.connect(db_path)) as db, db:
            db.executescript(f'''CREATE TABLE {name}(
                rowid TEXT, id INTEGER PRIMARY KEY, label TEXT, {score} INT, note TEXT,
                payload BLOB, cost REAL, hidden_calculation TEXT AS (upper(label)));
                CREATE TABLE no_rowid(bucket TEXT COLLATE NOCASE, seq INT, label TEXT,
                    PRIMARY KEY(bucket COLLATE BINARY,seq)) WITHOUT ROWID;
                CREATE TABLE hidden_keys(rowid,_rowid_,oid,value);
                CREATE VIEW unsupported_view AS SELECT id FROM {name};
                PRAGMA user_version=11;''')
            db.executemany(f'''INSERT INTO {name} (rowid,id,label,{score},note,payload,cost)
                VALUES('rowid-shadow',?,?,?,?,?,?)''', [
                    (MAX_INT, MARKER, 3, None, b'\x00\xff', 0.125),
                    (7, MARKER, 2, None, b'\x00\x00', 1.25),
                    (1, MARKER, 2, None, b'\x00\xff', 1.25),
                    (MIN_INT, 'unreturned database row', 1, None, b'', 3.125),
                    (4, MARKER, 2, 'not null', b'\x00\xff', 3.125),
                ])
            db.executemany('INSERT INTO no_rowid VALUES(?,?,?)', [('a',2,'a2'),('A',1,'A1'),('a',1,'a1')])
            optional_virtual = []
            if 'ENABLE_FTS5' in {row[0] for row in db.execute('PRAGMA compile_options')}:
                db.execute('CREATE VIRTUAL TABLE virtual_docs USING fts5(entry)')
                optional_virtual = ['virtual_docs','virtual_docs_data']
        pristine = hashlib.sha256(db_path.read_bytes()).digest()

        def cli(request, ok=True, database=db_path):
            payload = request if isinstance(request, bytes) else json.dumps(request, ensure_ascii=False).encode('utf-8')
            result = subprocess.run([str(binary),str(database),'preview-select','-'],input=payload,
                                    capture_output=True,timeout=10)
            assert (result.returncode == 0) == ok, (result.stderr, result.returncode)
            if not ok:
                assert not result.stdout
                assert MARKER.encode() not in result.stderr
                return result.stderr.decode('utf-8')
            assert not result.stderr
            preview = json.loads(result.stdout)
            assert preview['format'] == 'forma-sqlite-select-preview' and preview['version'] == 1
            assert preview['executed'] is False
            assert set(preview) == {'format','version','executed','sql','stable_by','bindings','limit'}
            assert MARKER.encode() not in result.stdout and b'unreturned database row' not in result.stdout
            return preview,result.stdout

        request = draft(TABLE, ['id','label'], [
            ['ge',SCORE,['integer','2']],['eq','label',['text',MARKER]],['is_null','note']], [[SCORE,'asc']],2)
        preview, wire = cli(request)
        assert preview['stable_by'] == 'rowid'
        assert preview['bindings'] == [dict(slot=1,type='integer',role='filter'), dict(slot=2,type='text',role='filter'),
                                       dict(slot=3,type='integer',role='limit')]
        assert '\"t\".\"_rowid_\" ASC' in preview['sql']
        assert (preview,wire) == cli(request)
        # Only the external oracle steps the compiled template, against a separate
        # read-only SQLite connection and with its own independently decoded values.
        with closing(sqlite3.connect(db_path.as_uri()+'?mode=ro', uri=True)) as sqlite:
            rows = sqlite.execute(preview['sql'],native_bindings(request)).fetchall()
            assert rows == [(1,MARKER),(7,MARKER)]
            assert rows == sqlite.execute(f'''SELECT id,label FROM {name} WHERE {score}>=? AND label=? AND note IS NULL
                                             ORDER BY {score}, _rowid_ LIMIT ?''',(2,MARKER,2)).fetchall()
            wide = draft(TABLE,['id','payload'],[['eq','id',['integer',str(MAX_INT)]],
                        ['eq','payload',['blob','00ff']],['lt','cost',['real','3ff4000000000000']]], [],1)
            max_preview, output = cli(wide)
            assert str(MAX_INT).encode() not in output and b'00ff' not in output
            assert sqlite.execute(max_preview['sql'],native_bindings(wide)).fetchall() == [(MAX_INT,b'\x00\xff')]
            without = draft('no_rowid',['label'],[],[['bucket','asc']],3)
            stable,_ = cli(without)
            assert stable['stable_by']=='primary_key'
            assert sqlite.execute(stable['sql'],native_bindings(without)).fetchall() == [('A1',),('a1',),('a2',)]
            null_test = draft(TABLE,['id'],[['is_not_null','note']],[],2)
            null_preview,_ = cli(null_test)
            assert sqlite.execute(null_preview['sql'],native_bindings(null_test)).fetchall() == [(4,)]
            assert sqlite.execute('PRAGMA user_version').fetchone() == (11,)

        for table in [*optional_virtual, 'unsupported_view', 'missing', 'sqlite_schema', 'hidden_keys', TABLE.upper(),
                      "x'); PRAGMA main.user_version=912; --"]:
            cli(draft(table,['id']),ok=False)
        for column in ['id; SELECT 9','ID','hidden_calculation','*','', '_rowid_']:
            cli(draft(TABLE,[column]),ok=False)
        for edit_at, value in [
            (1,2), (3,[]), (3,['id','id']), (4,[['join','label',['text',MARKER]]]),
            (4,[['eq','label',['null']]]), (4,[['eq','id',['integer','9223372036854775808']]]),
            (4,[['eq','id',['integer',4]]]), (4,[['is_not_null','note',['null']]]),
            (4,[['eq','label',['text','x'*(16*1024+1)]]]),
            (5,[['id','desc limit 2']]), (5,[['id','asc'],['id','desc']]),
            (6,129), (6,0), (6,'1'),
        ]:
            broken=copy.deepcopy(request)
            broken[edit_at]=value
            cli(broken,ok=False)
        cli(b'{"table":"duplicate","table":"object is not the versioned draft"}',ok=False)
        too_big = json.dumps(request).encode()
        assert '32 KiB' in cli(too_big + b' '*(32*1024+1-len(too_big)),ok=False)
        missing = Path(tmp) / 'never-created.sqlite'
        cli(request,ok=False,database=missing)
        assert not missing.exists()
        cli_wrong = subprocess.run([str(binary),str(db_path),'preview-select',json.dumps(request)],capture_output=True,timeout=10)
        assert cli_wrong.returncode and not cli_wrong.stdout
        assert MARKER.encode() not in cli_wrong.stderr
        assert hashlib.sha256(db_path.read_bytes()).digest() == pristine
        print(f"PASS: actual preview CLI + independent Python SQLite {sqlite3.sqlite_version}: exact Unicode identifiers, bound i64/REAL/TEXT/BLOB, deterministic rowid/PK order, no execution/value output, rejected unsupported drafts, unchanged SHA-256")


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    verify(parser.parse_args().binary.resolve(strict=True))
