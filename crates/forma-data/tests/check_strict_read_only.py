#!/usr/bin/env python3
"""Independent controlled SQLite read-only/strict CLI sidecar checks."""

import argparse
import ctypes
import hashlib
import json
import os
import sqlite3
import struct
import subprocess
import sys
import tempfile
from contextlib import closing
from pathlib import Path


MASK_CREATE, MASK_DELETE, MASK_MOVED_FROM, MASK_MOVED_TO = 0x100, 0x200, 0x40, 0x80
EVENT = struct.Struct('=iIII')
DRAFT = json.dumps(['FORMA-SQLITE-SELECT',1,'fixture',['id'],[],[],3]).encode('utf-8')


def native_file_events(folder, run):
    if not sys.platform.startswith('linux'):
        return run(), None
    # The independent Linux event check observes even companions created and
    # removed in a single CLI call. No tracing or attaching to the CLI process.
    libc = ctypes.CDLL(None,use_errno=True)
    libc.inotify_init1.argtypes=[ctypes.c_int]
    libc.inotify_add_watch.argtypes=[ctypes.c_int,ctypes.c_char_p,ctypes.c_uint32]
    fd=libc.inotify_init1(os.O_CLOEXEC|os.O_NONBLOCK)
    assert fd>=0, ctypes.get_errno()
    try:
        assert libc.inotify_add_watch(fd,os.fsencode(folder),MASK_CREATE|MASK_DELETE|MASK_MOVED_FROM|MASK_MOVED_TO)>=0, ctypes.get_errno()
        result=run()
        try:
            raw=os.read(fd,65536)
        except BlockingIOError:
            raw=b''
    finally:
        os.close(fd)
    changes=[]
    cursor=0
    while cursor < len(raw):
        _,mask,_,size=EVENT.unpack_from(raw,cursor)
        cursor+=EVENT.size
        path=os.fsdecode(raw[cursor:cursor+size].split(b'\0',1)[0])
        changes.append((mask,path))
        cursor+=size
    return result,changes


def create(folder,mode):
    folder.mkdir()
    path=folder/'база.sqlite'
    with closing(sqlite3.connect(path)) as db,db:
        assert db.execute('PRAGMA journal_mode='+mode).fetchone()==(mode.lower(),)
        db.executescript('CREATE TABLE fixture(id INTEGER PRIMARY KEY); INSERT INTO fixture VALUES(1);')
    assert names(folder)=={path.name}
    return path


def names(directory):
    return {p.name for p in directory.iterdir()}


def digest(path):
    return hashlib.sha256(path.read_bytes()).digest()


def companions(path):
    return {path.name+'-wal',path.name+'-shm'}


def run_cli(binary,path,command,*args,strict=False,payload=None):
    argv=[str(binary)]
    if strict:
        argv.append('--strict-read-only')
    argv += [str(path),command,*args]
    return subprocess.run(argv,capture_output=True,input=payload,timeout=10)


def verify(binary):
    with tempfile.TemporaryDirectory(prefix='forma-strict-open-') as tmp:
        parent=Path(tmp)
        allowed=[('schema',(),None),('query',('SELECT id FROM fixture',),None),('preview-select',('-',),DRAFT)]
        baseline=allowed+[('preview',('INSERT INTO fixture VALUES(2)',),None)]
        for command,args,data in baseline:
            database=create(parent/('baseline-'+command),'WAL')
            before=digest(database)
            result, events=native_file_events(database.parent,lambda:run_cli(binary,database,command,*args,payload=data))
            assert result.returncode==0,(command,result.stderr)
            assert digest(database)==before
            if events is not None:
                created={path for mask,path in events if mask&MASK_CREATE}
                assert companions(database)<=created,(command,events)
                if command=='preview':
                    deleted={path for mask,path in events if mask&MASK_DELETE}
                    assert companions(database)<=deleted,(command,events)
            if command!='preview':
                assert names(database.parent)=={database.name}|companions(database)
            else:
                assert names(database.parent)=={database.name}

        clean=create(parent/'strict-clean','WAL')
        before=digest(clean)
        for command,args,data in allowed:
            error,events=native_file_events(clean.parent,lambda:run_cli(binary,clean,command,*args,strict=True,payload=data))
            assert error.returncode and not error.stdout
            assert 'before opening SQLite' in error.stderr.decode('utf-8')
            assert 'standalone SQLite snapshot' in error.stderr.decode('utf-8')
            assert names(clean.parent)=={clean.name} and before==digest(clean)
            assert events is None or events==[],events
        refused,events=native_file_events(clean.parent,lambda:run_cli(binary,clean,'preview','-',strict=True))
        assert refused.returncode and b'legacy preview executes a transaction' in refused.stderr
        assert events is None or events==[]
        assert names(clean.parent)=={clean.name}

        standalone=create(parent/'strict-standalone','DELETE')
        before=digest(standalone)
        for command,args,data in allowed:
            output,events=native_file_events(standalone.parent,lambda:run_cli(binary,standalone,command,*args,strict=True,payload=data))
            assert output.returncode==0,(command,output.stderr)
            assert not output.stderr
            assert events is None or events==[],events
            if command=='schema':
                assert b'fixture' in output.stdout
            elif command=='query':
                assert output.stdout.splitlines()==[b'id',b'1']
            else:
                preview=json.loads(output.stdout)
                assert preview['executed'] is False and 'FROM main."fixture"' in preview['sql']
            assert digest(standalone)==before and names(standalone.parent)=={standalone.name}
        denied=run_cli(binary,standalone,'query','DELETE FROM fixture RETURNING id',strict=True)
        assert denied.returncode and not denied.stdout and digest(standalone)==before
        cold_companion=Path(str(standalone)+'-journal')
        cold_companion.write_bytes(b'isolated companion sentinel, not a recovery target')
        sentinels={p.name:digest(p) for p in standalone.parent.iterdir()}
        error,events=native_file_events(standalone.parent,lambda:run_cli(binary,standalone,'schema',strict=True))
        assert error.returncode and b'journal companions' in error.stderr
        assert {p.name:digest(p) for p in standalone.parent.iterdir()}==sentinels
        assert events is None or events==[]

        active_folder=parent/'strict-active'
        active_folder.mkdir()
        active=active_folder/'active.sqlite'
        with closing(sqlite3.connect(active)) as writer:
            writer.executescript('PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE fixture(id); INSERT INTO fixture VALUES(7);')
            assert names(active_folder)=={active.name}|companions(active)
            stable={p.name:digest(p) for p in active_folder.iterdir() if not p.name.endswith('-shm')}
            output,events=native_file_events(active_folder,lambda:run_cli(binary,active,'schema',strict=True))
            assert output.returncode and b'existing companions still require WAL coordination' in output.stderr
            assert {p.name:digest(p) for p in active_folder.iterdir() if not p.name.endswith('-shm')}==stable
            assert events is None or events==[]
            with closing(sqlite3.connect(active.as_uri()+'?mode=ro',uri=True)) as independent:
                assert independent.execute('SELECT id FROM fixture').fetchall()==[(7,)]

        print(f"PASS: frozen/default CLI clean-WAL sidecar repro; strict schema/query/SELECT-preview on a standalone snapshot and pre-open WAL/companion refusal, hashes unchanged (independent SQLite {sqlite3.sqlite_version}, Linux native file events={sys.platform.startswith('linux')})")


if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary',type=Path)
    verify(parser.parse_args().binary.resolve(strict=True))
