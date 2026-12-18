#!/usr/bin/env python3
"""Independent Python SQLite observer for real forma-db backup and restore."""

import argparse
import os
import signal
import sqlite3
import subprocess
import tempfile
import time
from pathlib import Path


DDL = """
CREATE TABLE notes (id INTEGER PRIMARY KEY,title TEXT, bin BLOB, score INTEGER);
CREATE INDEX notes_title ON notes(title COLLATE NOCASE);
CREATE VIEW readable AS SELECT title FROM notes;
PRAGMA user_version=9;
"""
ROWS = [(1, 'раньше', b'\x00', None), (2, 'Ош 北京 🦀', b'\x00\xff', 2**63 - 1)]


def verify(binary):
    binary = binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='forma-snapshot-check-') as tmp:
        d = Path(tmp)
        active, snapshot, restored = (d / n for n in ('live данные.sqlite', 'backup.sqlite', 'restored.sqlite'))

        def run(src, op, dst, *args, ok=True):
            p = subprocess.run([str(binary), str(src), op, str(dst), *args], encoding='utf-8', capture_output=True, timeout=9)
            assert (p.returncode == 0) == ok, (p.returncode, p.stderr)
            return p

        def snapshot_probe(path, immutable=False):
            uri = path.resolve().as_uri() + '?mode=ro' + ('&immutable=1' if immutable else '')
            db = sqlite3.connect(uri, uri=True)
            try:
                rows = db.execute('SELECT id,title,bin,score FROM notes ORDER BY id').fetchall()
                return (rows, db.execute('PRAGMA integrity_check').fetchall(), db.execute('PRAGMA user_version').fetchone(),
                        db.execute("SELECT type,name FROM sqlite_schema ORDER BY name").fetchall())
            finally:
                db.close()

        db = sqlite3.connect(active)
        try:
            assert db.execute('PRAGMA journal_mode=WAL').fetchone() == ('wal',)
            db.execute('PRAGMA wal_autocheckpoint=0')
            db.executescript(DDL)
            db.execute('INSERT INTO notes VALUES(?,?,?,?)', ROWS[0])
            db.commit()
            db.execute('PRAGMA wal_checkpoint(TRUNCATE)')
            db.execute('INSERT INTO notes VALUES(?,?,?,?)', ROWS[1])
            db.commit()
            # Immutable read proves row two resides in committed WAL, not the physical base file.
            assert snapshot_probe(active, immutable=True)[0] == ROWS[:1]
            wal = Path(str(active) + '-wal')
            db.execute('BEGIN IMMEDIATE')
            db.execute('INSERT INTO notes VALUES(?,?,?,?)', (3, 'uncommitted fixture', b'', 3))
            before = (active.read_bytes(), wal.read_bytes())
            assert 'backed up; pages=' in run(active, 'backup', snapshot).stdout
            assert (active.read_bytes(), wal.read_bytes()) == before
            expected = (ROWS, [('ok',)], (9,), [('table','notes'), ('index','notes_title'), ('view','readable')])
            assert snapshot_probe(snapshot) == expected
            assert not Path(str(snapshot) + '-wal').exists()
            copy_bytes = snapshot.read_bytes()
            if os.name == 'posix':
                snapshot.chmod(0o400)
            try:
                assert 'restored; pages=' in run(snapshot, 'restore', restored).stdout
            finally:
                if os.name == 'posix':
                    snapshot.chmod(0o600)
            assert snapshot_probe(restored) == expected
            assert snapshot.read_bytes() == copy_bytes
            run(snapshot, 'restore', active, ok=False)
            run(active, 'backup', snapshot, ok=False)
            assert (active.read_bytes(), wal.read_bytes()) == before and snapshot.read_bytes() == copy_bytes
        finally:
            db.rollback()
            db.close()

        corrupt = d / 'corrupt.sqlite'
        with sqlite3.connect(snapshot) as probe:
            page_size = probe.execute('PRAGMA page_size').fetchone()[0]
            root_page = probe.execute("SELECT rootpage FROM sqlite_schema WHERE name='notes'").fetchone()[0]
        payload = bytearray(snapshot.read_bytes())
        payload[page_size * (root_page - 1)] ^= 255  # Corrupt exactly one table root in a disposable fixture.
        corrupt.write_bytes(payload)
        never = d / 'not-published.sqlite'
        p = run(corrupt, 'restore', never, ok=False)
        assert ('integrity' in p.stderr or 'SQLite could not complete' in p.stderr) and not never.exists()
        assert corrupt.read_bytes() == payload and snapshot_probe(restored)[0] == ROWS
        run(snapshot, 'restore', never, '--max-bytes', '4096', ok=False)
        assert not never.exists()
        lock_db = sqlite3.connect(restored)
        try:
            lock_db.execute('BEGIN EXCLUSIVE')
            result = run(restored, 'backup', never, '--timeout-ms', '150', ok=False)
            assert 'deadline exceeded' in result.stderr and not never.exists()
            if os.name == 'posix':
                with subprocess.Popen([str(binary), str(restored), 'backup', str(never)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, encoding='utf-8') as app:
                    time.sleep(0.25)
                    assert app.poll() is None, 'fixture should still be waiting on an exclusive lock'
                    app.send_signal(signal.SIGINT)
                    _, err = app.communicate(timeout=4)
                    assert app.returncode == 130 and 'cancelled' in err, (app.returncode, err)
        finally:
            lock_db.rollback()
            lock_db.close()
        assert not never.exists() and not list(d.glob('.forma-snapshot-*'))
        print(f'PASS: online WAL snapshot and standalone restore with independent SQLite {sqlite3.sqlite_version}, intact source, no clobber, corruption/size/deadline rejection' + (', Ctrl+C' if os.name == 'posix' else ''))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    verify(parser.parse_args().binary)
