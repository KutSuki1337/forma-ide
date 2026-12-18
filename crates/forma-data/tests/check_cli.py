#!/usr/bin/env python3
"""Exercise the installed forma-db program, then reopen its file with Python's own SQLite."""

import argparse
import sqlite3
import subprocess
import tempfile
from pathlib import Path


def verify(binary: Path) -> None:
    binary = binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="forma-db-check-") as temp:
        db = Path(temp, "данные 数据.sqlite")

        def cli(*args: str, stdin: str | None = None, success: bool = True) -> str:
            proc = subprocess.run(
                [str(binary), str(db), *args], input=stdin, encoding="utf-8",
                capture_output=True, timeout=15, check=False,
            )
            if (proc.returncode == 0) != success:
                raise AssertionError(f"forma-db {args[0]} returned {proc.returncode}: {proc.stderr}")
            return proc.stdout

        def rows():
            # File URI comes from a temporary Path, never from SQL or a model response.
            conn = sqlite3.connect(db.resolve().as_uri() + "?mode=ro", uri=True)
            try:
                return conn.execute("SELECT id, label, missing, bytes FROM note ORDER BY id").fetchall()
            finally:
                conn.close()

        assert cli("create").strip() == "created"
        assert db.read_bytes()[:16] == b"SQLite format 3\0"
        cli("create", success=False)
        cli("commit", "CREATE TABLE note(id INTEGER PRIMARY KEY, label TEXT, missing, bytes BLOB)")
        nop = "INSERT INTO note VALUES(7,'только просмотр',NULL,x'10');"
        assert "rolled back" in cli("preview", "-", stdin=nop)
        assert rows() == []
        text = "Ош • 北京 • 🦀"
        script = "INSERT INTO note VALUES (9223372036854775807, 'Ош • 北京 • 🦀', NULL, x'00FF10');"
        assert "committed" in cli("commit", "-", stdin=script)
        expected = [(2**63 - 1, text, None, b"\x00\xff\x10")]
        assert rows() == expected
        cli("commit", "DELETE FROM note; INSERT INTO missing VALUES(1)", success=False)
        assert rows() == expected
        cli("preview", "UPDATE note SET label='не сохранять'")
        assert rows() == expected
        assert '"note"' in cli("schema")
        query = cli("query", "SELECT id, label, missing, bytes FROM note")
        assert query.splitlines() == ["id\tlabel\tmissing\tbytes", '9223372036854775807\t"Ош • 北京 • 🦀"\tNULL\tX\'00FF10\'']
        print(f"PASS: on-disk DDL/DML, rollback, independent reopen and exact values; Python SQLite {sqlite3.sqlite_version}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to forma-db or forma-db.exe")
    verify(parser.parse_args().binary)
