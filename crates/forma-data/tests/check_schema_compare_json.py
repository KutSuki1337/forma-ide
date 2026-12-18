#!/usr/bin/env python3
"""Independent Python SQLite oracle for the structured schema-only delta."""

import argparse
import collections
import hashlib
import json
import sqlite3
import subprocess
import sys
import tempfile
from contextlib import closing
from pathlib import Path

sys.dont_write_bytecode = True
from check_table_inspector import expected as relationships, ident, pragma

TABLE = 'данные "общие" и \'цитата\''
INDEX = 'индекс "по \'коду\'"'
PARENT = 'родитель'


def affinity(type_name, strict):
    name = type_name.upper()
    if strict and name == 'ANY':
        return 'ANY'
    for targets, key in [(('INT',), 'INTEGER'), (('CHAR','CLOB','TEXT'), 'TEXT'),
                         (('BLOB',), 'BLOB'), (('REAL','FLOA','DOUB'), 'REAL')]:
        if (key == 'BLOB' and not name) or any(target in name for target in targets):
            return key
    return 'NUMERIC'


def native(db):
    notices = []
    tables = {}
    def note(kind, table, name):
        notices.append(dict(kind=kind, table=table, name=name))
    raw_rows, = db.execute('SELECT count(*) FROM main.sqlite_schema').fetchone()
    classes = db.execute('PRAGMA main.table_list').fetchall()
    row_count = raw_rows + len(classes)
    for name, table in db.execute("SELECT name, tbl_name FROM main.sqlite_schema WHERE type='trigger'"):
        note('trigger', table, name)
    for schema, name, kind, _, without_rowid, strict, *_ in classes:
        assert schema == 'main'
        if name.lower().startswith('sqlite_'):
            continue
        if kind != 'table':
            note({'virtual':'virtual_table', 'shadow':'shadow_table', 'view':'view'}.get(kind, 'unknown_table_class'), None, name)
            continue
        rel = relationships(db, name)
        cols = []
        for position, col, declared, not_null, default, pk, hidden, *_ in pragma(db, 'table_xinfo', name):
            column = dict(position=position, name=col, declared_type=declared,
                          affinity=affinity(declared, strict), not_null=bool(not_null),
                          primary_key_position=pk, has_default=default is not None,
                          kind={0:'ordinary', 2:'virtual_generated', 3:'stored_generated'}.get(hidden, 'unsupported_column_kind'))
            if column['has_default']:
                note('column_default_value', name, col)
            if hidden:
                note('generated_expression' if hidden in (2,3) else 'unsupported_column_kind', name, col)
            cols.append(column)
        for index in rel['indexes']:
            if index['partial']:
                note('partial_index_predicate', name, index['name'])
            if any(term['kind']=='expression' for term in index['terms']):
                note('index_expression', name, index['name'])
        indexes = rel['indexes']
        foreign = [{k:v for k,v in entry.items() if k != 'id'} for entry in rel['foreign_keys']]
        tables[name] = dict(name=name, strict=bool(strict), without_rowid=bool(without_rowid), columns=cols,
                            indexes=indexes, foreign_keys=sorted(foreign, key=fk_order))
        row_count += len(cols) + sum(1+len(i['terms']) for i in indexes) + sum(len(k['columns']) for k in foreign)
    return tables, sorted(notices, key=lambda x:(x['kind'], x['table'] is not None, x['table'] or '', x['name'])), row_count


def fk_identity(fk):
    return fk['references_table'], tuple((p['from'], p['to'] is not None, p['to'] or '') for p in fk['columns'])


def fk_action(fk):
    return fk['on_delete'], fk['on_update'], fk['match']


def fk_order(fk):
    return fk_identity(fk), fk_action(fk)


def edited(a,b):
    return dict(before=a, after=b, fields=[k for k in sorted(a.keys() | b.keys()) if a.get(k) != b.get(k)])


def named(old, new):
    a,b = ({entry['name']:entry for entry in batch} for batch in (old,new))
    return dict(added=[b[k] for k in sorted(b.keys() - a.keys())],
                removed=[a[k] for k in sorted(a.keys() - b.keys())],
                changed=[dict(name=k, **edited(a[k],b[k])) for k in sorted(a.keys() & b.keys()) if a[k] != b[k]])


def fk_delta(old, new):
    result = dict(added=[], removed=[], changed=[])
    for key in sorted({fk_identity(f) for f in old+new}):
        a,b = ([f for f in side if fk_identity(f) == key] for side in (old,new))
        left_actions, right_actions = (collections.Counter(map(fk_action, side)) for side in (a,b))
        def extras(side, counts):
            entries = {fk_action(f):f for f in side}
            return [entries[action] for action in sorted(counts.elements())]
        l, r = extras(a, left_actions - right_actions), extras(b, right_actions - left_actions)
        n = min(len(l),len(r))
        result['changed'].extend(edited(x,y) for x,y in zip(l[:n],r[:n]))
        result['removed'].extend(l[n:])
        result['added'].extend(r[n:])
    return result


def compare_native(before, after):
    a, b = before[0], after[0]
    result = dict(added=[b[k] for k in sorted(b.keys() - a.keys())],
                  removed=[a[k] for k in sorted(a.keys() - b.keys())], changed=[])
    for name in sorted(a.keys() & b.keys()):
        l, r = a[name], b[name]
        properties = {k:dict(before=l[k],after=r[k]) for k in ('strict','without_rowid') if l[k]!=r[k]}
        cols = named(l['columns'],r['columns'])
        indexes = named(l['indexes'],r['indexes'])
        links = fk_delta(l['foreign_keys'],r['foreign_keys'])
        if properties or any(any(section.values()) for section in (cols,indexes,links)):
            result['changed'].append(dict(name=name, properties=properties, columns=cols, indexes=indexes, foreign_keys=links))
    return result, dict(before=before[1], after=after[1])


def setup(path, after=False):
    first, second = ("removed_α", "added_β")
    subject, parent, index = map(ident,(TABLE,PARENT,INDEX))
    with closing(sqlite3.connect(path)) as db, db:
        db.execute('PRAGMA foreign_keys=ON')
        db.execute(f'CREATE TABLE {parent}(a INTEGER,b TEXT,PRIMARY KEY(a,b),UNIQUE(b)) WITHOUT ROWID')
        db.execute(f'INSERT INTO {parent} VALUES(?,?)', (7,'B'))
        if after:
            db.executescript(f'''CREATE TABLE {subject}(
                label TEXT NOT NULL DEFAULT 'opaque_after_default', a BLOB, b TEXT, z NEWTYPE,
                PRIMARY KEY(label,a), FOREIGN KEY(b) REFERENCES {parent}(b) ON UPDATE RESTRICT,
                FOREIGN KEY(a,b) REFERENCES {parent}(a,b) ON UPDATE RESTRICT ON DELETE SET NULL);
                CREATE UNIQUE INDEX {index} ON {subject} (b COLLATE NOCASE DESC);
                CREATE INDEX expression_index ON {subject} (upper(label)) WHERE b <> 'after_opaque_predicate';
                CREATE TABLE {ident(second)}(flag TEXT);
                CREATE TABLE "строгая"(v ANY) STRICT;''')
        else:
            db.executescript(f'''CREATE TABLE {subject}(
                a INTEGER, label TEXT DEFAULT 'opaque_before_default', b TEXT, y BLOB,
                PRIMARY KEY(a,label), FOREIGN KEY(a,b) REFERENCES {parent}(a,b) ON UPDATE CASCADE ON DELETE SET NULL,
                FOREIGN KEY(b) REFERENCES {parent}(b) ON UPDATE RESTRICT);
                CREATE INDEX {index} ON {subject} (b COLLATE NOCASE);
                CREATE INDEX expression_index ON {subject} (lower(label)) WHERE b <> 'before_opaque_predicate';
                CREATE TABLE {ident(first)}(flag TEXT);
                CREATE TABLE "строгая"(v ANY);''')
        db.executescript(f'''CREATE VIEW unsupported_view AS SELECT * FROM absent_source;
            CREATE TRIGGER unsupported_trigger AFTER INSERT ON {subject} BEGIN SELECT 1; END;
            CREATE TABLE generated_columns (x INT, y INT AS (x+1));
            CREATE TABLE pragma_index_list(name TEXT, origin TEXT);
            INSERT INTO pragma_index_list VALUES ('spoofed_index', 'c');
            PRAGMA user_version=11;''')
        if 'ENABLE_FTS5' in {row[0] for row in db.execute('PRAGMA compile_options')}:
            db.execute('CREATE VIRTUAL TABLE virtual_docs USING fts5(entry)')
        db.execute(f'INSERT INTO {subject} (a,label,b) VALUES (?,?,?)', (7,'stored_fixture_not_output', 'B'))


def verify(binary):
    with tempfile.TemporaryDirectory(prefix='forma-schema-diff-') as tmp:
        root = Path(tmp)
        left,right = root / 'до.sqlite', root / 'после.sqlite'
        setup(left)
        setup(right,after=True)
        hash_paths = lambda: [hashlib.sha256(path.read_bytes()).digest() for path in (left,right)]
        pristine = hash_paths()
        with closing(sqlite3.connect(left.as_uri()+'?mode=ro', uri=True)) as a, closing(sqlite3.connect(right.as_uri()+'?mode=ro', uri=True)) as b:
            before, after = native(a), native(b)

        def cli(before_path, after_path, *args, ok=True):
            p = subprocess.run([str(binary),str(before_path),'compare-schema-json',str(after_path),*args],capture_output=True,timeout=10)
            assert (p.returncode == 0) == ok, p.stderr
            if ok:
                assert not p.stderr
                result = json.loads(p.stdout)
                assert result['format'] == 'forma-sqlite-schema-diff' and result['schema'] == 'main'
                assert result['version'] == 1 and result['schema_equivalence'] == 'not_assessed'
                return result,p.stdout
            assert not p.stdout
            return p.stderr.decode('utf-8')

        report, bytes_out = cli(left,right)
        tables, unsupported = compare_native(before,after)
        assert report['tables'] == tables and report['unsupported'] == unsupported
        assert report['status'] == 'supported_differences'
        assert report['tables']['added'][0]['name'] == 'added_β'
        assert report['tables']['removed'][0]['name'] == 'removed_α'
        named_table, = [e for e in report['tables']['changed'] if e['name'] == TABLE]
        assert any('primary_key_position' in col['fields'] for col in named_table['columns']['changed'])
        assert any('not_null' in col['fields'] for col in named_table['columns']['changed'])
        assert any(ix['name']==INDEX and ix['after']['unique'] for ix in named_table['indexes']['changed'])
        assert named_table['foreign_keys']['changed'][0]['fields'] == ['on_update']
        for marker in ('opaque_before_default','opaque_after_default','before_opaque_predicate','after_opaque_predicate',
                       'absent_source','stored_fixture_not_output','spoofed_index','CREATE TABLE'):
            assert marker.encode() not in bytes_out
        assert cli(left,right)[1] == bytes_out
        reverse, _ = cli(right,left)
        assert (reverse['tables'], reverse['unsupported']) == compare_native(after,before)
        same, _ = cli(left,left)
        assert same['status']=='no_supported_differences' and all(not rows for rows in same['tables'].values())
        assert same['unsupported']['before'] and same['unsupported']['after']
        for kind in ('raw_ddl','default_values','index_expressions','partial_index_predicates'):
            assert kind in report['not_compared']
        actual_n = before[2] + after[2]
        assert cli(left,right,'--max-rows',str(actual_n),'--max-bytes',str(len(bytes_out)))[1] == bytes_out
        assert 'row limit' in cli(left,right,'--max-rows',str(actual_n-1),ok=False)
        assert 'byte limit' in cli(left,right,'--max-bytes',str(len(bytes_out)-1),ok=False)
        absent = root / 'no-after.sqlite'
        cli(left,absent,ok=False)
        assert not absent.exists()
        assert pristine == hash_paths(), 'comparison modified one of the source databases'
        print(f"PASS: real CLI vs Python SQLite {sqlite3.sqlite_version}: exact Unicode structured deltas, FK/PK/actions, opaque flags, stable order, both bounded and unchanged by SHA-256")


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    verify(parser.parse_args().binary.resolve(strict=True))
