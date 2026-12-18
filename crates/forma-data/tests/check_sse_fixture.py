#!/usr/bin/env python3
"""Independent Python SSE framing oracle for the real offline CLI."""

import hashlib
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile


MAX_BYTES = 256 * 1024
PRIVATE = (
    b"fixture-private-id", b"fixture-private-name", b"fixture-private-comment",
    b"fixture-private-data", b"fixture-private-arg", b"path-must-not-leak",
)


def oracle(body):
    text = body.decode("utf-8-sig", "strict")
    lines = re.split(r"\r\n|\r|\n", text)
    events = []
    kind = "message"
    comments = ignored = ids = retries = 0
    data = []
    pending = False
    for line in lines[:-1]:
        if line == "":
            if data:
                events.append({
                    "index": len(events) + 1, "event_kind": kind,
                    "data_lines": len(data), "data_bytes": len("\n".join(data).encode()),
                })
            data, kind, pending = [], "message", False
            continue
        pending = True
        if line.startswith(":"):
            comments += 1
            continue
        field, _, value = line.partition(":")
        value = value.removeprefix(" ")
        if field == "data":
            data.append(value)
        elif field == "event":
            kind = "message" if value in ("", "message") else "custom"
        elif field == "id" and "\0" not in value:
            ids += 1
        elif field == "retry" and re.fullmatch(r"[0-9]+", value):
            retries += 1
        else:
            ignored += 1
    return {
        "format": "forma-sse-fixture-summary", "version": 1,
        "fixture_bytes": len(body), "events": events, "payloads_included": False,
        "discarded_incomplete_tail": bool(pending or lines[-1]),
        "comment_lines": comments, "ignored_field_lines": ignored,
        "id_fields": ids, "retry_fields": retries,
    }


def cli(exe, fixture, *extra, reason=None):
    result = subprocess.run([str(exe), "inspect-sse", str(fixture), *extra], input=b"fixture-private-data",
                            capture_output=True, timeout=5, check=False)
    assert all(mark not in result.stdout + result.stderr for mark in PRIVATE)
    if reason is not None:
        assert result.returncode != 0 and not result.stdout
        assert reason.encode() in result.stderr
        return None
    assert result.returncode == 0 and not result.stderr
    assert result.stdout.endswith(b"\n") and 0 < len(result.stdout) <= 64 * 1024
    assert len(result.stdout.splitlines()) == 1
    return json.loads(result.stdout)


def success(exe, path, body):
    path.write_bytes(body)
    before = hashlib.sha256(path.read_bytes()).digest(), path.stat().st_mtime_ns
    result = cli(exe, path)
    assert result == oracle(body)
    assert (hashlib.sha256(path.read_bytes()).digest(), path.stat().st_mtime_ns) == before
    return result


def check(exe, root):
    fixture = root / "path-must-not-leak ë fixture.sse"
    body = ("\ufeff:fixture-private-comment\r\nevent:fixture-private-name\r"
            "id:fixture-private-id\nretry: 0007\r\ndata:  Ж\n"
            "data:fixture-private-data:a\r\n\r\n"
            "DATA: case matters\rretry: 2 4\r\nid: fixture\0invalid\n"
            "data\n\ndata:discard unfinished\r").encode()
    result = success(exe, fixture, body)
    assert result["events"] == [
        {"index": 1, "event_kind": "custom", "data_lines": 2,
         "data_bytes": len(" Ж\nfixture-private-data:a".encode())},
        {"index": 2, "event_kind": "message", "data_lines": 1, "data_bytes": 0},
    ]
    assert result["discarded_incomplete_tail"] and result["ignored_field_lines"] == 3

    # The first CR ends the native parser's 4 KiB input chunk after the BOM;
    # the next read begins with its LF. The Rust tiny-chunk tests additionally
    # split a multi-byte UTF-8 scalar across receives.
    fragmented = b"\xef\xbb\xbf:" + b"p" * 4094 + b"\r\ndata:two:colons\r\n\r\n"
    success(exe, fixture, fragmented)
    success(exe, fixture, b"event: a\n\ndata:\n\nevent: x\ndata: value\n")
    success(exe, fixture, b"\xef\xbb\xbf")
    success(exe, fixture, b"")
    success(exe, fixture, b"\n" * MAX_BYTES)

    for invalid, reason in [
        (b"\n" * (MAX_BYTES + 1), "exceeds 256 KiB"),
        (b"data:" + b"x" * (8 * 1024), "line exceeds 8 KiB"),
        ((b"data:" + b"x" * 6000 + b"\n") * 3 + b"\n", "event data exceeds 16 KiB"),
        (b"data\n\n" * 129, "more than 128"),
        (b"data: first complete\n\n:fixture-private-data\xc3", "not strict UTF-8"),
    ]:
        fixture.write_bytes(invalid)
        before = hashlib.sha256(fixture.read_bytes()).digest()
        cli(exe, fixture, reason=reason)
        assert hashlib.sha256(fixture.read_bytes()).digest() == before
    cli(exe, "-", reason="expected an explicit fixture path")
    cli(exe, "file:/no-local-file", reason="expected an explicit fixture path")
    cli(exe, fixture, "fixture-private-arg", reason="without options")
    cli(exe, root, reason="ordinary file")
    cli(exe, root / "child" / ".." / fixture.name, reason="without links, traversal or a URL")

    if os.name == "posix":
        real_parent = root / "real"
        real_parent.mkdir()
        real_file = real_parent / "one.sse"
        real_file.write_bytes(b"data: synthetic\n\n")
        alias = root / "path-must-not-leak alias"
        leaf = root / "path-must-not-leak link.sse"
        alias.symlink_to(real_parent, target_is_directory=True)
        leaf.symlink_to(real_file)
        cli(exe, alias / real_file.name, reason="without links, traversal or a URL")
        cli(exe, leaf, reason="ordinary file")
        hard = root / "hard.sse"
        os.link(real_file, hard)
        cli(exe, hard, reason="ordinary file")
        fifo = root / "path-must-not-leak pipe.sse"
        os.mkfifo(fifo, 0o600)
        cli(exe, fifo, reason="ordinary file")

    # Independent negative transport probe: the real CLI sees an otherwise
    # valid numeric loopback URL, but no connection reaches a bound listener.
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(0.15)
        port = listener.getsockname()[1]
        cli(exe, f"http://127.0.0.1:{port}/fixture", reason="expected an explicit fixture path")
        try:
            connection, _ = listener.accept()
        except TimeoutError:
            pass
        else:
            connection.close()
            raise AssertionError("offline fixture preview opened a socket to the loopback listener")


if __name__ == "__main__":
    executable = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="forma-sse-fixture-oracle-") as temp:
        check(executable, Path(temp).resolve())
    print("PASS: native offline CLI vs Python SSE framing oracle; file/link/limit refusals, unchanged fixture, no payload leak or loopback connection")
