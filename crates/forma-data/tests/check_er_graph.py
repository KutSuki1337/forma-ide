#!/usr/bin/env python3
"""Independent Python SQLite oracle for forma-db's bounded catalog ER graph."""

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
from check_schema_compare_json import affinity
from check_table_inspector import ident, pragma

PARENT = 'родитель "составной\'ключ" Parent'
PARENT_REF = PARENT.replace('Parent', 'PARENT')
CHILD = 'дочерняя "связь\'тест"'
OUTSIDE = 'outside.sqlite'
ASCII_FOLD = str.maketrans('ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz')


def fold(name):
    return name.translate(ASCII_FOLD)


def native(db):
    row_count, = db.execute('SELECT count(*) FROM main.sqlite_schema').fetchone()
    classified = db.execute('PRAGMA main.table_list').fetchall()
    row_count += len(classified)
    nodes, refs, by_name = {}, {}, {}
    for schema,name,kind,_,without_rowid,strict,*_ in classified:
        assert schema == 'main'
        if fold(name).startswith('sqlite_'):
            continue
        id = 'main:'+name
        inventory = dict(id=id,name=name,kind={'table':'table','view':'view','virtual':'virtual_table',
                                              'shadow':'shadow_table'}.get(kind,'unknown_table_class'),
                         status='unsupported',strict=None,without_rowid=None,columns=[])
        if kind == 'table':
            inventory.update(status='present',strict=bool(strict),without_rowid=bool(without_rowid))
            fields=pragma(db, 'table_xinfo', name)
            row_count += len(fields)
            for col in fields:
                position,col_name,declared,notnull=col[:4]
                pk,hidden=col[5:7]
                inventory['columns'].append(dict(name=col_name,position=position,declared_type=declared,
                                                 affinity=affinity(declared,strict),not_null=bool(notnull),
                                                 primary_key_position=pk,kind={0:'ordinary',2:'virtual_generated',3:'stored_generated'}.get(hidden,'unsupported_column_kind')))
            inventory['columns'].sort(key=lambda row:row['position'])
            refs[id]=pragma(db,'foreign_key_list',name)
            row_count += len(refs[id])
        nodes[id]=inventory
        by_name[fold(name)] = id

    unresolved = collections.defaultdict(list)
    for entries in refs.values():
        for entry in entries:
            if fold(entry[2]) not in by_name:
                unresolved[fold(entry[2])].append(entry[2])
    for key, names in unresolved.items():
        system = key.startswith('sqlite_')
        id = ('unsupported:' if system else 'missing:')+key
        nodes[id] = dict(id=id,name=min(names),kind='system_reference' if system else 'missing_table',
                         status='unsupported' if system else 'missing',strict=None,without_rowid=None,columns=[])
        by_name[key]=id

    edges=[]
    for origin in sorted(refs):
        groups=collections.defaultdict(list)
        for row in refs[origin]:
            groups[row[0]].append(row)
        source_cols = {fold(col['name']):col['name'] for col in nodes[origin]['columns']}
        for fk_id,group in sorted(groups.items()):
            group.sort(key=lambda col:col[1])
            _,_,declaration,_,_,update,delete,match,*_=group[0]
            destination = by_name[fold(declaration)]
            target = nodes[destination]
            target_cols = {fold(col['name']):col['name'] for col in target['columns']}
            pk = sorted((col['primary_key_position'],col['name']) for col in target['columns'] if col['primary_key_position'])
            pk_ok = [pos for pos,_ in pk] == list(range(1,len(group)+1))
            base_status = {'present':'resolved','missing':'missing_table','unsupported':'unsupported_table'}[target['status']]
            terms=[]
            for _, position, _, declared_from, declared_to, *_ in group:
                from_col = source_cols.get(fold(declared_from))
                to_col = None
                if base_status != 'resolved':
                    state = base_status
                elif from_col is None:
                    state = 'missing_source_column'
                elif declared_to is not None:
                    to_col = target_cols.get(fold(declared_to))
                    state = 'explicit' if to_col is not None else 'missing_target_column'
                elif pk_ok:
                    to_col = pk[position][1]
                    state = 'implicit_primary_key'
                else:
                    state = 'implicit_primary_key_unavailable'
                terms.append(dict(position=position,declared_from=declared_from,declared_to=declared_to,
                                  **{'from':from_col,'to':to_col},resolution=state))
            status = 'unresolved_columns' if base_status=='resolved' and any(t['to'] is None for t in terms) else base_status
            edges.append(dict(id=f'fk:{origin}:{fk_id}',source=origin,target=destination,declared_target=declaration,
                              fk_id=fk_id,status=status,self_relation=origin==destination,on_update=update,on_delete=delete,
                              match=match,columns=terms))
    return dict(format='forma-sqlite-er-graph',version=1,schema='main',coverage='declared_relationships_only',
                nodes=[nodes[k] for k in sorted(nodes)],edges=edges), row_count


def setup(db_path):
    parent, ref, child = map(ident,(PARENT,PARENT_REF,CHILD))
    with closing(sqlite3.connect(db_path)) as db, db:
        db.executescript(f'''
            CREATE TABLE {parent}("Code'left" INTEGER,"Name""right" TEXT, PRIMARY KEY("Name""right","Code'left")) WITHOUT ROWID;
            CREATE TABLE {child}(x TEXT,y INT,ex TEXT,ex2 INT,missing INT REFERENCES "{OUTSIDE}"(id),
                missing_case INT REFERENCES "OUTSIDE.SQLITE"(id),
                unsupported INT REFERENCES unmatched_view(id),
                reserved INT REFERENCES sqlite_schema(name),
                partial INT REFERENCES {ref}, bogus INT REFERENCES {ref}(nonexistent_column),
                FOREIGN KEY(x,y) REFERENCES {ref} ON UPDATE CASCADE ON DELETE RESTRICT,
                FOREIGN KEY(ex,ex2) REFERENCES {ref}("name""right","code'left") ON UPDATE SET NULL ON DELETE NO ACTION);
            CREATE TABLE "Self"(id INTEGER PRIMARY KEY,parent INT REFERENCES "SELF");
            CREATE TABLE "local.literal"(id INT PRIMARY KEY);
            CREATE TABLE "Literal link"(x REFERENCES "local.literal"(id));
            CREATE VIEW unmatched_view AS SELECT id FROM missing_source;
            CREATE TABLE metadata_only(x TEXT DEFAULT 'never_default_output' CHECK(x<>'never_check_output'),
                y AS (upper(x)));
            CREATE INDEX test_partial ON metadata_only (x) WHERE x <> 'never_predicate_output';
            INSERT INTO metadata_only(x) VALUES ('never_row_output');
            PRAGMA user_version=11;
        ''')
        if 'ENABLE_FTS5' in {row[0] for row in db.execute('PRAGMA compile_options')}:
            db.executescript('CREATE VIRTUAL TABLE virtual_docs USING fts5(entry); CREATE TABLE virtual_link(x REFERENCES virtual_docs(rowid));')


def verify(binary):
    with tempfile.TemporaryDirectory(prefix='forma-er-') as tmp:
        root=Path(tmp)
        path=root/'граф.sqlite'
        outside=root/OUTSIDE
        setup(path)
        with closing(sqlite3.connect(outside)) as another,another:
            another.execute('CREATE TABLE parent_record(id INTEGER PRIMARY KEY)')
        def hashes():
            return [hashlib.sha256(file.read_bytes()).digest() for file in (path,outside)]
        pristine=hashes()

        def cli(*args,ok=True,database=path):
            p=subprocess.run([str(binary),str(database),'er-graph',*args],capture_output=True,timeout=10,cwd=root)
            assert (p.returncode==0)==ok,(p.returncode,p.stderr)
            if ok:
                assert not p.stderr
                return json.loads(p.stdout),p.stdout
            assert not p.stdout
            return p.stderr.decode('utf-8')

        with closing(sqlite3.connect(path.as_uri()+'?mode=ro',uri=True)) as sqlite:
            expected,row_count=native(sqlite)
        result,wire=cli()
        assert result==expected
        assert cli()[1]==wire
        assert not any(marker in wire for marker in (b'never_default_output', b'never_check_output',b'never_predicate_output',b'never_row_output',b'missing_source',b'CREATE TABLE',b'has_default'))
        assert all(any(e['target']==n['id'] for n in result['nodes']) for e in result['edges'])
        children=[e for e in result['edges'] if e['source']=='main:'+CHILD]
        cascade,=[e for e in children if e['on_update']=='CASCADE']
        assert cascade['target']=='main:'+PARENT and cascade['status']=='resolved'
        assert [x['to'] for x in cascade['columns']]==['Name"right',"Code'left"]
        assert all(x['resolution']=='implicit_primary_key' and x['declared_to'] is None for x in cascade['columns'])
        exact,=[e for e in children if e['on_update']=='SET NULL']
        assert [x['declared_to'] for x in exact['columns']]==['name"right',"code'left"]
        assert [x['to'] for x in exact['columns']]==['Name"right',"Code'left"]
        self_loop,=[e for e in result['edges'] if e['self_relation']]
        assert self_loop['source']==self_loop['target']=='main:Self'
        missing=[e for e in children if e['status']=='missing_table']
        assert len(missing)==2 and len({e['target'] for e in missing})==1
        assert any(e['status']=='unsupported_table' for e in children)
        assert {e['columns'][0]['resolution'] for e in children if e['status']=='unresolved_columns'}=={'missing_target_column','implicit_primary_key_unavailable'}
        assert any(n['kind']=='system_reference' and n['status']=='unsupported' for n in result['nodes'])
        assert any(e['target']=='main:local.literal' and e['status']=='resolved' for e in result['edges'])
        limits=['--max-nodes',str(len(result['nodes'])),'--max-edges',str(len(result['edges'])),
                '--max-rows',str(row_count),'--max-bytes',str(len(wire))]
        assert cli(*limits)[1]==wire
        for i,reason in enumerate(('node limit','edge limit','row limit','byte limit')):
            modified=limits[:]
            modified[2*i+1]=str(int(limits[2*i+1])-1)
            assert reason in cli(*modified,ok=False)
        cli('--timeout-ms','0',ok=False)
        absent=root/'never-created.sqlite'
        cli(ok=False,database=absent)
        assert not absent.exists()
        assert hashes()==pristine
        print(f"PASS: ER CLI exactly matches independent Python SQLite {sqlite3.sqlite_version}: composite/implicit PK and self-link mapping, missing/unsupported refs, deterministic complete bounds, no DDL/values, both files unchanged by SHA-256")


if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary',type=Path)
    verify(parser.parse_args().binary.resolve(strict=True))
