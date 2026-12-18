#!/usr/bin/env python3
"""Independent Python JSON + SQLite oracle for forma-db's typed JSON exchange."""

import argparse
import copy
import hashlib
import json
import os
import sqlite3
import struct
import subprocess
import tempfile
from contextlib import closing, contextmanager
from pathlib import Path


TABLE = 'данные "quoted"'
SQL_TABLE = '"данные ""quoted"""'
DDL = f'''CREATE TABLE {SQL_TABLE}(
    id INTEGER PRIMARY KEY ON CONFLICT REPLACE,
    "text, column" TEXT NOT NULL, raw BLOB, maybe, raw_text TEXT,
    bits, nonfinite, empty_blob BLOB, empty_text TEXT
)'''
MIN, MAX = -(2**63), 2**63 - 1
MAX_FILE_BYTES = 32 * 1024 * 1024


@contextmanager
def connect(path, **options):
    with closing(sqlite3.connect(path, **options)) as db, db:
        yield db


def encoded_value(kind, value):
    if kind == "null":
        assert value is None
        return ["null"]
    if kind == "integer":
        return ["integer", str(value)]
    if kind == "real":
        return ["real", struct.pack(">d", value).hex()]
    if kind == "blob":
        return ["blob", value.hex()]
    assert kind == "text"
    try:
        return ["text", value.decode("utf-8")]
    except UnicodeDecodeError:
        return ["text-bytes", value.hex()]


def read_database(path):
    with connect(path.resolve().as_uri() + '?mode=ro', uri=True) as db:
        cols = db.execute(
            'SELECT name, type, "notnull", pk, dflt_value IS NOT NULL '
            "FROM pragma_table_xinfo(?, 'main') ORDER BY cid",
            (TABLE,),
        ).fetchall()
        strict, = db.execute(
            "SELECT strict FROM pragma_table_list(?) WHERE schema='main' AND name=?",
            (TABLE, TABLE),
        ).fetchone()
        header = [["FORMA-SQLITE-JSON", 1, len(cols), bool(strict)]]
        probes = []
        for name, declared, not_null, primary_key, has_default in cols:
            header.append(["column", name, declared, bool(not_null), primary_key, bool(has_default)])
            column = '"' + name.replace('"', '""') + '"'
            probes.extend((f"typeof({column})", f"CASE typeof({column}) WHEN 'text' THEN CAST({column} AS BLOB) ELSE {column} END"))
        data = db.execute(f"SELECT {', '.join(probes)} FROM {SQL_TABLE} ORDER BY id").fetchall()
    return header, [["row", *(encoded_value(*row[i:i + 2]) for i in range(0, len(row), 2))] for row in data]


def seal(body):
    checksum = hashlib.sha256(b"Forma SQLite typed JSON v1\0")

    def digest(value):
        # Implement the documented typed transcript independently of Rust/serde.
        if isinstance(value, list):
            checksum.update(b"[" + struct.pack("<Q", len(value)))
            for field in value:
                digest(field)
        elif isinstance(value, str):
            utf8 = value.encode("utf-8")
            checksum.update(b"s" + struct.pack("<Q", len(utf8)))
            checksum.update(utf8)
        elif isinstance(value, bool):
            checksum.update(b"t" if value else b"f")
        else:
            assert isinstance(value, int) and value >= 0
            checksum.update(b"u" + struct.pack("<Q", value))

    for record in body:
        digest(record)
    return ["end", sum(record[0] == "row" for record in body), checksum.hexdigest()]


def verify(binary):
    binary = binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="forma-typed-json-") as temp:
        base = Path(temp)
        source, copy_db, interchange = base / "源.sqlite", base / "копия.sqlite", base / "数据.json"

        def cli(db, *args, ok=True):
            result = subprocess.run([str(binary), str(db), *map(str, args)],
                                    encoding="utf-8", capture_output=True, timeout=15)
            assert (result.returncode == 0) == ok, (args[0], result.stderr)
            return result

        def create(name, ddl=DDL):
            path = base / name
            with connect(path) as db:
                db.execute(ddl)
            return path

        create(source.name)
        with connect(source) as sqlite:
            sqlite.executemany(f"INSERT INTO {SQL_TABLE} VALUES(?,?,?,?,CAST(? AS TEXT),?,?,?,?)", [
                (MIN, '[["Москва, 北京 🦀"]] / \\ \u0000 \r\n', b"\x00\xff\xa5", None,
                 b"\xff\x00", -0.0, float("inf"), b"", ""),
                (0, "\x01" * 340_000, b"", "text in a column without affinity", b"abc\x00def",
                 5e-324, -float("inf"), b"\x00", ""),
                (MAX, "end", b"hello\x00", 0, "Привет".encode(),
                 1.2345678901234567, 0.0, b"", "z"),
            ])
        header, rows = read_database(source)
        assert rows[0][1] == ["integer", "-9223372036854775808"]
        assert rows[2][1] == ["integer", "9223372036854775807"]
        assert rows[0][3:8] == [["blob", "00ffa5"], ["null"], ["text-bytes", "ff00"],
                               ["real", "8000000000000000"], ["real", "7ff0000000000000"]]
        assert rows[1][5:8] == [["text", "abc\x00def"], ["real", "0000000000000001"],
                               ["real", "fff0000000000000"]]
        source_bytes = source.read_bytes()
        expected = header + rows
        assert "rows=3" in cli(source, "export-json", TABLE, interchange).stdout
        content = interchange.read_bytes()
        with interchange.open(encoding="utf-8") as exported:
            assert json.load(exported) == expected + [seal(expected)]
        assert source.read_bytes() == source_bytes
        create(copy_db.name)
        assert "rows=3" in cli(copy_db, "import-json", TABLE, interchange).stdout
        assert read_database(copy_db) == (header, rows), "SQLite classes, text bytes or float bits changed"

        # Accept a fully independent, differently formatted standard JSON producer.
        independent = base / "independent.json"
        independent.write_bytes(json.dumps(expected + [seal(expected)], ensure_ascii=True,
                                           indent=2).replace("\n", "\r\n").encode("utf-8"))
        copy_independent = create("copy-independent.sqlite")
        assert "rows=3" in cli(copy_independent, "import-json", TABLE, independent).stdout
        assert read_database(copy_independent) == (header, rows)
        cli(source, "export-json", TABLE, interchange, ok=False)
        assert interchange.read_bytes() == content
        wrong_destination = base / "no-export.json"
        cli(source, "export-json", "absent", wrong_destination, ok=False)
        assert not wrong_destination.exists()
        missing_target = base / "no-database.sqlite"
        cli(missing_target, "import-json", TABLE, independent, ok=False)
        assert not missing_target.exists()

        conflict = create("conflict.sqlite")
        with connect(conflict) as db:
            db.execute(f'INSERT INTO {SQL_TABLE} (id,"text, column") VALUES(?, ?)', (MAX, "pre-existing"))
        prior_conflict = read_database(conflict)
        cli(conflict, "import-json", TABLE, independent, ok=False)
        assert read_database(conflict) == prior_conflict  # No REPLACE and no good prefix.

        rejected = create("rejected.sqlite")
        rejected_input = base / "rejected.json"
        for malformed in (content[:-4], content + b"[]", json.dumps({"data": [1]}).encode(),
                          json.dumps(expected + [["end", 3, "0" * 64]]).encode()):
            rejected_input.write_bytes(malformed)
            cli(rejected, "import-json", TABLE, rejected_input, ok=False)
            assert read_database(rejected)[1] == []

        would_coerce = copy.deepcopy(expected)
        would_coerce[-1][2] = ["integer", "42"]  # Valid wire + checksum; TEXT would coerce it.
        rejected_input.write_text(json.dumps(would_coerce + [seal(would_coerce)]), encoding="utf-8")
        result = cli(rejected, "import-json", TABLE, rejected_input, ok=False)
        assert "storage class" in result.stderr and read_database(rejected)[1] == []
        mismatched = create("mismatched.sqlite", DDL.replace('"text, column" TEXT', '"text, column" BLOB'))
        cli(mismatched, "import-json", TABLE, independent, ok=False)
        assert read_database(mismatched)[1] == []

        oversized = base / "too-big.json"
        with oversized.open("wb") as file:
            file.truncate(MAX_FILE_BYTES + 1)
        cli(rejected, "import-json", TABLE, oversized, ok=False)
        large_payload = create("too-big.sqlite")
        with connect(large_payload) as db:
            db.execute(f'''INSERT INTO {SQL_TABLE}(id, "text, column", raw) VALUES
                        (1, 'small', X'01'), (2, 'big', zeroblob(2200000))''')
        cli(large_payload, "export-json", TABLE, wrong_destination, ok=False)
        assert not wrong_destination.exists()
        if os.name == "posix":
            assert interchange.stat().st_mode & 0o077 == 0
            alias = base / "interchange-link.json"
            alias.symlink_to(independent)
            cli(rejected, "import-json", TABLE, alias, ok=False)
            alias.unlink()
            alias.symlink_to(wrong_destination)
            cli(source, "export-json", TABLE, alias, ok=False)
            assert alias.is_symlink() and not wrong_destination.exists()
            # Canonical parent aliases remain supported (e.g. macOS /var).
            real_directory = base / "actual-directory"
            real_directory.mkdir()
            directory_alias = base / "directory-alias"
            directory_alias.symlink_to(real_directory, target_is_directory=True)
            cli(source, "export-json", TABLE, directory_alias / "alias-output.json")
            assert (real_directory / "alias-output.json").read_bytes() == content
        assert read_database(rejected)[1] == []
        assert not list(base.rglob('.forma-json-*'))
        print(f"PASS: CLI typed JSON, Python SQLite {sqlite3.sqlite_version}, reciprocal JSON/digest/exact types and float bits, no overwrite or partial files, rollback on conflict/corruption/coercion")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    verify(parser.parse_args().binary)
