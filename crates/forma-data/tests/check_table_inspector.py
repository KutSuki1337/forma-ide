#!/usr/bin/env python3
"""Independent Python SQLite oracle for forma-db's local schema relationships."""

import argparse
import json
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path


TABLE = 'заметки "вложено" и \'кавычки\''
PARENT = 'родитель "А" и \'Б\''
COMPOSITE = 'уникальный "составной\'ключ"'
EXPRESSION = 'выражение "фильтр\'ключ"'
LEFT_CHILD = "x'код"
RIGHT_CHILD = 'y"имя'
LEFT_PARENT = "pk'код"
RIGHT_PARENT = 'pk"имя'


def ident(name):
    return '"' + name.replace('"', '""') + '"'


def pragma(db, name, arg):
    # Python SQLite quotes the literal independently of the Rust implementation.
    literal, = db.execute("SELECT quote(?)", (arg,)).fetchone()
    return db.execute(f"PRAGMA main.{name}({literal})").fetchall()


def expected(db, table):
    schema, name, kind, _, without_rowid, strict, *_ = pragma(db, 'table_list', table)[0]
    assert (schema, name, kind) == ('main', table, 'table')
    indexes = []
    for _seq, index, unique, origin, partial, *_ in pragma(db, 'index_list', table):
        terms = []
        for position, cid, name, reverse, collation, key, *_ in pragma(db, 'index_xinfo', index):
            target = {-1: 'rowid', -2: 'expression'}.get(cid, 'column')
            terms.append(dict(position=position, kind=target, column_id=cid, name=name,
                              descending=bool(reverse), collation=collation, key=bool(key)))
        indexes.append(dict(name=index, unique=bool(unique), partial=bool(partial),
                            origin={'c': 'create_index', 'pk': 'primary_key', 'u': 'unique_constraint'}[origin],
                            terms=sorted(terms, key=lambda x: x['position'])))
    foreign = {}
    for link_id, position, target, source_col, target_col, on_update, on_delete, match, *_ in pragma(db, 'foreign_key_list', table):
        group = foreign.setdefault(link_id, dict(id=link_id, references_table=target, on_update=on_update,
                                                 on_delete=on_delete, match=match, columns=[]))
        assert (group['references_table'], group['on_update'], group['on_delete'], group['match']) == (target, on_update, on_delete, match)
        group['columns'].append(dict(position=position, **{'from': source_col, 'to': target_col}))
    for group in foreign.values():
        group['columns'].sort(key=lambda x: x['position'])
    return dict(format='forma-sqlite-table-relationships', version=1, schema='main', table=table,
                strict=bool(strict), without_rowid=bool(without_rowid),
                indexes=sorted(indexes, key=lambda x: x['name'].encode('utf-8')),
                foreign_keys=[foreign[k] for k in sorted(foreign)])


def verify(binary):
    with tempfile.TemporaryDirectory(prefix='forma-relationships-') as tmp:
        base = Path(tmp)
        path = base / 'связи.sqlite'
        with closing(sqlite3.connect(path)) as db, db:
            db.executescript(f'''
                CREATE TABLE {ident(PARENT)} ({ident(LEFT_PARENT)} INTEGER, {ident(RIGHT_PARENT)} TEXT,
                    PRIMARY KEY({ident(LEFT_PARENT)}, {ident(RIGHT_PARENT)})) WITHOUT ROWID;
                CREATE TABLE fallback(id INTEGER PRIMARY KEY);
                CREATE TABLE {ident(TABLE)} (id INTEGER PRIMARY KEY, label TEXT, implicit INTEGER,
                    {ident(LEFT_CHILD)} INTEGER, {ident(RIGHT_CHILD)} TEXT,
                    UNIQUE(label, {ident(RIGHT_CHILD)}),
                    FOREIGN KEY({ident(LEFT_CHILD)},{ident(RIGHT_CHILD)}) REFERENCES {ident(PARENT)}({ident(LEFT_PARENT)},{ident(RIGHT_PARENT)})
                        ON UPDATE CASCADE ON DELETE SET NULL,
                    FOREIGN KEY(implicit) REFERENCES fallback ON UPDATE RESTRICT ON DELETE NO ACTION
                ) STRICT;
                CREATE UNIQUE INDEX {ident(COMPOSITE)} ON {ident(TABLE)} ({ident(LEFT_CHILD)} DESC, label COLLATE NOCASE);
                CREATE INDEX {ident(EXPRESSION)} ON {ident(TABLE)} (lower(label), {ident(RIGHT_CHILD)} COLLATE RTRIM DESC)
                    WHERE label <> 'predicate_only_opaque';
                CREATE VIEW not_a_table AS SELECT id FROM {ident(TABLE)};
                CREATE TABLE "main.literal"(id INTEGER PRIMARY KEY);
                CREATE TABLE "Mixed case"(id INTEGER PRIMARY KEY);
                CREATE TABLE pragma_index_list(name TEXT, origin TEXT);
                CREATE VIEW pragma_index_xinfo AS SELECT * FROM pragma_index_list;
                INSERT INTO pragma_index_list VALUES ('spoofed_index', 'c');
                INSERT INTO {ident(TABLE)}(id,label) VALUES (9,'stored_user_row_not_read');
                PRAGMA user_version=11;
            ''')
            if 'ENABLE_FTS5' in {row[0] for row in db.execute('PRAGMA compile_options')}:
                db.execute('CREATE VIRTUAL TABLE virtual_docs USING fts5(entry)')
                optional_virtual = ['virtual_docs', 'virtual_docs_data']
            else:
                optional_virtual = []
            baseline = {table: expected(db, table) for table in (TABLE, PARENT, 'main.literal', 'Mixed case')}
        pristine = path.read_bytes()

        def cli(table, *args, ok=True, database=path):
            result = subprocess.run([str(binary), str(database), 'inspect-table', table, *args],
                                    capture_output=True, timeout=10)
            assert (result.returncode == 0) == ok, (table, result.stderr)
            if ok:
                assert not result.stderr
                return json.loads(result.stdout), result.stdout
            assert not result.stdout
            return result.stderr.decode('utf-8')

        for table, wanted in baseline.items():
            snapshot, wire = cli(table)
            assert snapshot == wanted, table
            assert b'spoofed_index' not in wire and b'predicate_only_opaque' not in wire
            assert b'stored_user_row_not_read' not in wire
            assert b'CREATE ' not in wire and b'hidden' not in wire

        observed, wire = cli(TABLE)
        assert observed['strict'] and not observed['without_rowid']
        indexes = {index['name']: index for index in observed['indexes']}
        assert indexes[COMPOSITE]['unique'] and not indexes[COMPOSITE]['partial']
        assert indexes[COMPOSITE]['terms'][0]['name'] == LEFT_CHILD
        assert indexes[COMPOSITE]['terms'][0]['descending'] and indexes[COMPOSITE]['terms'][0]['key']
        assert indexes[COMPOSITE]['terms'][1]['collation'] == 'NOCASE'
        assert indexes[COMPOSITE]['terms'][2]['kind'] == 'rowid' and not indexes[COMPOSITE]['terms'][2]['key']
        assert indexes[EXPRESSION]['partial'] and indexes[EXPRESSION]['terms'][0]['kind'] == 'expression'
        assert indexes[EXPRESSION]['terms'][0]['name'] is None
        assert indexes[EXPRESSION]['terms'][1]['name'] == RIGHT_CHILD
        assert any(ix['origin'] == 'unique_constraint' for ix in observed['indexes'])
        parent, = [f for f in observed['foreign_keys'] if f['references_table'] == PARENT]
        assert parent['on_update'] == 'CASCADE' and parent['on_delete'] == 'SET NULL'
        assert [tuple((part['from'], part['to'])) for part in parent['columns']] == [(LEFT_CHILD, LEFT_PARENT), (RIGHT_CHILD, RIGHT_PARENT)]
        implicit, = [f for f in observed['foreign_keys'] if f['references_table'] == 'fallback']
        assert implicit['columns'][0]['to'] is None
        assert (implicit['on_update'], implicit['on_delete']) == ('RESTRICT', 'NO ACTION')
        assert baseline[PARENT]['without_rowid'] and baseline[PARENT]['indexes'][0]['origin'] == 'primary_key'

        rows = (1 + sum(1 + len(ix['terms']) for ix in observed['indexes'])
                + sum(len(fk['columns']) for fk in observed['foreign_keys']))
        exact, exact_wire = cli(TABLE, '--max-rows', str(rows), '--max-bytes', str(len(wire)))
        assert (exact, exact_wire) == (observed, wire)
        assert 'row limit' in cli(TABLE, '--max-rows', str(rows - 1), ok=False)
        assert 'byte limit' in cli(TABLE, '--max-bytes', str(len(wire) - 1), ok=False)
        for invalid in ["not_a_table", *optional_virtual, "absent", "mixed CASE", "main.Mixed case",
                        "sqlite_schema", "sqlite_temp_schema", "missing'); PRAGMA main.user_version=42; --"]:
            cli(invalid, ok=False)
        other = base / 'not_created.sqlite'
        cli(TABLE, ok=False, database=other)
        assert not other.exists()
        assert path.read_bytes() == pristine
        with closing(sqlite3.connect(path)) as db:
            assert db.execute('PRAGMA user_version').fetchone() == (11,)
            assert db.execute(f'SELECT id FROM {ident(TABLE)}').fetchall() == [(9,)]
        print(f"PASS: real CLI matches Python SQLite {sqlite3.sqlite_version}: composite/unique/expression/partial indexes, terms/FKs/actions, Unicode and nested quoting, no rows or DDL, no writes, scoped refusal and bounds")


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    verify(parser.parse_args().binary.resolve(strict=True))
