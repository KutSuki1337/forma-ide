#!/usr/bin/env python3
"""Independent Python SQLite acceptance of bounded catalog completions."""

import argparse
import hashlib
import json
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path


TABLE = 'данные "сущность\'quotes"'
COLUMN = 'Имя "поля\'name"'
PRIVATE = 'private_synthetic_input_marker'
ASCII_FOLD = str.maketrans('ABCDEFGHIJKLMNOPQRSTUVWXYZ','abcdefghijklmnopqrstuvwxyz')


def fold(name):
    return name.translate(ASCII_FOLD)


def ident(name):
    return '"' + name.replace('"','""') + '"'


def known_candidates(db, kind, table):
    if kind=='table':
        return [(name,None) for scope,name,klass,*_ in db.execute('PRAGMA main.table_list')
                if scope=='main' and klass=='table' and name and not fold(name).startswith('sqlite_')]
    literal, = db.execute('SELECT quote(?)',(table,)).fetchone()
    return [(row[1],{0:'ordinary',2:'virtual_generated',3:'stored_generated'}[row[6]])
            for row in db.execute(f'PRAGMA main.table_xinfo({literal})') if row[1] and row[6] in (0,2,3)]


def expected(db, kind, table, fragment, limit):
    def priority(name):
        if name==fragment:
            return 0
        if fold(name)==fold(fragment):
            return 1
        if name.startswith(fragment):
            return 2
        if fold(name).startswith(fold(fragment)):
            return 3
        return None
    matching=[]
    for name,col_kind in known_candidates(db,kind,table):
        rank=priority(name)
        if rank is not None:
            matching.append((rank,fold(name),name,col_kind))
    matching.sort()
    result=[dict(name=name,insert_text=ident(name),match=('exact','ascii_exact','prefix','ascii_prefix')[rank],column_kind=col)
            for rank,_,name,col in matching[:limit]]
    return dict(format='forma-sqlite-completion',version=1,schema='main',context=kind,
                truncated=len(matching)>limit,items=result)


def verify(binary):
    with tempfile.TemporaryDirectory(prefix='forma-completion-') as tmp:
        folder=Path(tmp)
        path=folder/'поля.sqlite'
        wal=folder/'поля.sqlite-wal'
        shm=folder/'поля.sqlite-shm'

        def run(*args,ok=True,database=path):
            result=subprocess.run([str(binary),str(database),'complete',*args],capture_output=True,timeout=10)
            assert (result.returncode==0)==ok,(result.returncode,result.stderr)
            if ok:
                assert not result.stderr
                return json.loads(result.stdout),result.stdout
            assert not result.stdout
            assert PRIVATE.encode() not in result.stderr
            return result.stderr.decode('utf-8')

        def hash_file(path):
            return hashlib.sha256(path.read_bytes()).digest()

        with closing(sqlite3.connect(path)) as writer:
            assert writer.execute('PRAGMA journal_mode=WAL').fetchone()==('wal',)
            writer.executescript(f'''PRAGMA wal_autocheckpoint=0;
                CREATE TABLE "Select"("from" TEXT DEFAULT 'never_default_output', FraText TEXT, field INTEGER,
                    generated TEXT AS (upper("from")));
                INSERT INTO "Select" ("from",field) VALUES ('never_row_output',7);
                CREATE TABLE SELECTABLE(value);
                CREATE TABLE Selection(a);
                CREATE TABLE selection_track(a);
                CREATE TABLE {ident(TABLE)} (id INTEGER PRIMARY KEY, {ident(COLUMN)} TEXT, "order" TEXT);
                CREATE TABLE wal_catalog_only(a);
                CREATE VIEW selected_view AS SELECT anything FROM not_created_source;
                CREATE TABLE pragma_table_list(name TEXT);
                INSERT INTO pragma_table_list VALUES('never_spoofed_name');
            ''')
            optional_virtual=[]
            if 'ENABLE_FTS5' in {row[0] for row in writer.execute('PRAGMA compile_options')}:
                writer.execute('CREATE VIRTUAL TABLE selected_virtual USING fts5(entry)')
                optional_virtual=['selected_virtual','selected_virtual_data']
            writer.commit()
            assert len(wal.read_bytes())>32 and shm.is_file()
            assert b'wal_catalog_only' not in path.read_bytes(), 'WAL-only table was checkpointed before test'
            writer.execute('BEGIN IMMEDIATE')
            writer.execute('CREATE TABLE wal_tentative_only(id)')
            pristine=(hash_file(path),hash_file(wal))
            files=sorted(p.name for p in folder.iterdir())

            with closing(sqlite3.connect(path.as_uri()+'?mode=ro',uri=True)) as reader:
                cases=[
                    ('table',None,'Select','Select',2), ('table',None,'SELECT','SELECT',64),
                    ('table',None,'sEl','sEl',3), ('table',None,'','',64),
                    ('table',None,'"данные ""су','данные "су',6),
                    ('table',None,'wal','wal',24),
                    ('column','Select','FROM','FROM',24), ('column','Select','','',64),
                    ('column',TABLE,'"Имя ""по','Имя "по',24),
                    ('column',TABLE,ident(COLUMN),COLUMN,24),
                    ('column',TABLE,'имя','имя',24), ('column',TABLE,'ORDER','ORDER',24),
                ]
                for kind,table,typed_prefix,decoded,limit in cases:
                    args=[kind]+([] if table is None else [table])+[typed_prefix,'--limit',str(limit)]
                    observed,wire=run(*args)
                    correct=expected(reader,kind,table,decoded,limit)
                    assert observed==correct,(kind,table,typed_prefix,observed,correct)
                    assert all(marker not in wire for marker in (b'never_default_output',b'never_row_output',
                               b'never_spoofed_name',b'not_created_source',b'upper(',b'wal_tentative_only'))
                    assert run(*args)[1]==wire
                    for item in observed['items']:
                        if kind=='table':
                            reader.execute('EXPLAIN QUERY PLAN SELECT 1 FROM main.'+item['insert_text'])
                        else:
                            cursor=reader.execute(f'SELECT "t".{item["insert_text"]} FROM main.{ident(table)} AS "t" LIMIT 0')
                            assert cursor.description[0][0]==item['name']
                assert [item['name'] for item in run('table','wal')[0]['items']]==['wal_catalog_only']

            for args in (
                ['table',f'SELECT {PRIVATE}'], ['table',f'"a"; {PRIVATE}'],
                ['table','c.field'], ['table','x'*129], ['table','[prefix'], ['table','prefix','--other',PRIVATE],
                ['table','prefix','--limit',PRIVATE], ['table','prefix','--limit','65'],
                ['table','prefix','--limit','0'], [PRIVATE,'a'], ['column',PRIVATE,'a'],
                ['column','SELECT','from'],['column','selected_view','a'], ['column','sqlite_schema','a'],
                *(['column',table,'a'] for table in optional_virtual),
            ):
                run(*args,ok=False)
            assert pristine==(hash_file(path),hash_file(wal))
            assert sorted(p.name for p in folder.iterdir())==files
            writer.rollback()

        # Last writer closes: SQLite leaves the WAL-format header, but removes
        # both sidecars. Do not let a read-only OPEN recreate them.
        assert path.read_bytes()[18:20]==b'\x02\x02'
        assert not wal.exists() and not shm.exists()
        pristine=hash_file(path)
        files=sorted(p.name for p in folder.iterdir())
        assert 'WAL and SHM sidecars' in run('table','',ok=False)
        assert sorted(p.name for p in folder.iterdir())==files
        assert not wal.exists() and not shm.exists() and hash_file(path)==pristine

        ordinary=folder/'обычная.sqlite'
        with closing(sqlite3.connect(ordinary)) as db,db:
            db.execute('CREATE TABLE "order"("from" TEXT)')
        before=hash_file(ordinary)
        ordinary_files=sorted(p.name for p in folder.iterdir())
        assert run('table','ORder',database=ordinary)[0]['items'][0]['insert_text']=='"order"'
        assert before==hash_file(ordinary) and ordinary_files==sorted(p.name for p in folder.iterdir())
        missing=folder/PRIVATE
        run('table','',ok=False,database=missing)
        assert not missing.exists()
        print(f"PASS: actual completion CLI vs Python SQLite {sqlite3.sqlite_version}: exact quoted/Unicode/keyword identifiers, stable ranking/limits, static diagnostics, committed WAL visible without DB/WAL change or clean-WAL sidecar creation")


if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary',type=Path)
    verify(parser.parse_args().binary.resolve(strict=True))
