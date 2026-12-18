#!/usr/bin/env python3
"""Independent Python CSV + SQLite oracle for forma-db's user-facing round trip."""

import argparse
import csv
import hashlib
import sqlite3
import struct
import subprocess
import tempfile
from pathlib import Path


TABLE = 'данные "quoted"'
DDL = '''CREATE TABLE "данные ""quoted"""(
    id INTEGER PRIMARY KEY, "text, column" TEXT NOT NULL, raw BLOB, maybe,
    raw_text TEXT, fp REAL, empty_blob BLOB, empty_text TEXT
)'''
PROBE = '''SELECT id, "text, column", typeof(raw), hex(raw), typeof(maybe), maybe,
    typeof(raw_text), hex(raw_text), typeof(fp), fp, typeof(empty_blob), hex(empty_blob),
    typeof(empty_text), hex(empty_text) FROM "данные ""quoted""" ORDER BY id'''


def verify(binary):
    binary = binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="forma-typed-csv-") as temp:
        base = Path(temp)
        source, target, wrapped = base / "源.sqlite", base / "копия.sqlite", base / "данные.csv"
        with sqlite3.connect(source) as sqlite:
            sqlite.execute(DDL)
            rows = [(-(2**63), '=literal,"Москва; 北京"\r\nsecond 🦀', b"\x00\xff\xa5", None, b"\xff\x00", 1.2345678901234567, b"", ""),
                    (2**63 - 1, '"--"\n' * 17000, b"hello\x00", 0, 'abc\x00def'.encode(), float('inf'), b"", "")]
            sqlite.executemany('INSERT INTO "данные ""quoted""" VALUES(?,?,?,?,CAST(? AS TEXT),?,?,?)', rows)
            sqlite.commit()
            expected = sqlite.execute(PROBE).fetchall()
        for path in [target, base / "conflict.sqlite", base / "corrupt.sqlite", base / "loss.sqlite"]:
            with sqlite3.connect(path) as sqlite:
                sqlite.execute(DDL)
                if path.name == "conflict.sqlite":
                    sqlite.execute('INSERT INTO "данные ""quoted""" (id, "text, column") VALUES(?, ?)', (2**63 - 1, 'pre-existing'))

        def cli(db, *args, ok=True):
            p = subprocess.run([str(binary), str(db), *map(str, args)], encoding="utf-8", capture_output=True, timeout=15)
            assert (p.returncode == 0) == ok, (args[0], p.stderr)
            return p

        def read_probe(path):
            with sqlite3.connect(path.resolve().as_uri() + '?mode=ro', uri=True) as conn:
                return conn.execute(PROBE).fetchall()

        assert '"text, column"\t"TEXT"\ttrue\t0\tfalse' in cli(source, "table-info", TABLE).stdout
        assert "rows=2" in cli(source, "export-typed", TABLE, wrapped).stdout
        content = wrapped.read_bytes()
        with wrapped.open(encoding="utf-8", newline="") as wire:
            records = list(csv.reader(wire))
        assert records[0] == ["FORMA-SQLITE-CSV", "1", "8", "ordinary"]
        assert records[2] == ["C", "name:text, column", "type:TEXT", "notnull:1", "pk:0", "default:0"]
        assert records[-3][1:6] == ['i:-9223372036854775808', 't:' + rows[0][1], 'b:00ffa5', 'n:', 'x:ff00']
        assert records[-2][1] == "i:9223372036854775807"
        assert records[-2][2] == 't:' + rows[1][1]
        assert records[-2][4] == 'i:0' and records[-2][5] == 'x:61626300646566'
        assert records[-2][-2:] == ['b:', 't:']
        assert records[-3][-3] == 'r:' + struct.pack('>d', rows[0][5]).hex()

        def seal(body):
            h = hashlib.sha256(b"Forma SQLite typed CSV v1\0")
            for record in body:
                for field in record:
                    raw = field.encode('utf-8')
                    h.update(struct.pack('<Q', len(raw)))
                    h.update(raw)
                h.update(b'\xff' * 8)
            return ['END', str(sum(r[0] == 'R' for r in body)), h.hexdigest()]

        assert records[-1] == seal(records[:-1])
        assert "rows=2" in cli(target, "import-typed", TABLE, wrapped).stdout
        assert read_probe(target) == expected, "SQLite storage classes or exact values changed"
        cli(source, "export-typed", TABLE, wrapped, ok=False)
        assert wrapped.read_bytes() == content
        wrong_source = base / "not-table.csv"
        cli(source, "export-typed", "absent", wrong_source, ok=False)
        assert not wrong_source.exists() and not list(base.glob('.forma-csv-*'))
        oversized_db = base / "oversized.sqlite"
        with sqlite3.connect(oversized_db) as sqlite:
            sqlite.execute("CREATE TABLE data(id INTEGER PRIMARY KEY, payload)")
            sqlite.execute("INSERT INTO data VALUES(1, X'01'), (2, zeroblob(2200000))")
        cli(oversized_db, "export-typed", "data", wrong_source, ok=False)
        assert not wrong_source.exists() and not list(base.glob('.forma-csv-*'))
        conflict = base / "conflict.sqlite"
        cli(conflict, "import-typed", TABLE, wrapped, ok=False)
        assert [(r[0], r[1]) for r in read_probe(conflict)] == [(2**63 - 1, 'pre-existing')]
        truncated = base / "truncated.csv"
        truncated.write_bytes(content[:content.rindex(b"\nEND,") + 1])
        corrupt = base / "corrupt.sqlite"
        cli(corrupt, "import-typed", TABLE, truncated, ok=False)
        assert read_probe(corrupt) == []
        affinity = base / "affinity.csv"
        body = [r[:] for r in records[:-1]]
        body[-1][2] = 'i:42'  # Valid wire tag/checksum, but TEXT affinity would coerce it.
        with affinity.open('w', encoding='utf-8', newline='') as wire:
            csv.writer(wire).writerows(body + [seal(body)])
        rejected = cli(base / "loss.sqlite", "import-typed", TABLE, affinity, ok=False)
        assert 'storage class' in rejected.stderr and read_probe(base / "loss.sqlite") == []
        print(f"PASS: CLI typed CSV round trip, independent SQLite {sqlite3.sqlite_version}, checksums, exact storage classes, no overwrite, rollback on conflict/truncation/coercion")


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    verify(parser.parse_args().binary)
