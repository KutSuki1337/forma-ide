#!/usr/bin/env python3
"""Independent Python JSON oracle for the real offline OpenAPI CLI."""

import ctypes
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile


METHODS = ("get", "put", "post", "delete", "options", "head", "patch", "trace")
LIMIT = 512 * 1024
OPAQUE = b"opaque-fixture-marker"


def expected(data):
    def counted(pairs):
        output = {}
        for name, value in pairs:
            if name in output:
                raise ValueError("duplicate member")
            output[name] = value
        return output

    def refs(value):
        if isinstance(value, dict):
            return int("$ref" in value) + sum(refs(part) for part in value.values())
        if isinstance(value, list):
            return sum(refs(part) for part in value)
        return 0

    parsed = json.loads(data.decode("utf-8", "strict"), object_pairs_hook=counted)
    paths = [value for name, value in parsed.get("paths", {}).items() if name.startswith("/")]
    direct = [path for path in paths if "$ref" not in path]
    methods = {method: 0 for method in METHODS}
    references = 0
    for path in direct:
        for method in METHODS:
            if method in path:
                if "$ref" in path[method]:
                    references += 1
                else:
                    methods[method] += 1
    return {
        "format": "forma-openapi-metadata", "version": 1,
        "openapi_family": ".".join(parsed["openapi"].split(".")[:2]),
        "document_bytes": len(data), "paths_present": "paths" in parsed,
        "direct_path_items": len(paths), "inline_operations": sum(methods.values()),
        "inline_operations_by_method": methods,
        "omitted_path_items_with_ref": len(paths) - len(direct),
        "omitted_operation_slots_with_ref": references,
        "literal_ref_keys": refs(parsed), "references_resolved": False,
        "not_interpreted": ["callbacks", "components", "examples", "schemas", "security", "servers", "webhooks"],
    }


def cli(exe, path, *extra, reason=None):
    result = subprocess.run([str(exe), "inspect-openapi", str(path), *extra], input=OPAQUE,
                            capture_output=True, timeout=5, check=False)
    combined = result.stdout + result.stderr
    assert OPAQUE not in combined
    assert b"127.0.0.1" not in combined
    if reason is not None:
        assert result.returncode != 0 and not result.stdout
        assert reason.encode() in result.stderr
        return None
    assert result.returncode == 0 and not result.stderr
    assert result.stdout.endswith(b"\n") and 0 < len(result.stdout) <= 8192
    assert len(result.stdout.splitlines()) == 1
    return json.loads(result.stdout)


def sig(path):
    meta = path.stat()
    return hashlib.sha256(path.read_bytes()).digest(), meta.st_mtime_ns, meta.st_size


def check(exe, fixture, data):
    fixture.write_bytes(data)
    before = sig(fixture)
    output = cli(exe, fixture)
    assert output == expected(data)
    assert sig(fixture) == before
    return output


def document(version, **fields):
    return json.dumps({
        "openapi": version,
        "info": {"title": OPAQUE.decode() + " title", "version": OPAQUE.decode() + " version"},
        **fields,
    }, ensure_ascii=False).encode()


class OpenWatch:
    """Independent Linux IN_OPEN event probe on a synthetic reference target."""
    def __init__(self, path):
        self.fd = None
        if sys.platform == "linux":
            libc = ctypes.CDLL(None, use_errno=True)
            self.fd = libc.inotify_init1(os.O_CLOEXEC | os.O_NONBLOCK)
            assert self.fd >= 0
            assert libc.inotify_add_watch(self.fd, os.fsencode(path), 0x20) >= 0

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if self.fd is not None:
            os.close(self.fd)

    def has_open(self):
        if self.fd is None:
            return None
        try:
            return bool(os.read(self.fd, 4096))
        except BlockingIOError:
            return False


def check_inert_references(exe, folder):
    decoy = folder / "opaque-fixture-marker-reference.json"
    decoy.write_bytes(b"not a valid JSON decoy")
    fixture = folder / "opaque-fixture-marker selected.json"
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(0.15)
        url = f"http://127.0.0.1:{listener.getsockname()[1]}/{OPAQUE.decode()}"
        data = document("3.1.2", **{
            "paths": {
                "/opaque-fixture-marker/запись": {
                    "get": {"operationId": OPAQUE.decode(), "examples": [
                        {"value": OPAQUE.decode(), "$ref": decoy.name},
                    ], "responses": {"200": {"$ref": decoy.as_uri()}}},
                    "post": {"$ref": url},
                    "trace": {},
                },
                "/ref-only": {"$ref": url, "delete": {}},
                "/empty": {},
                "x-spec-extension": {"$ref": "#/components/schemas/Fixture"},
            },
            "servers": [{"url": url}],
            "security": [{"opaque-fixture-marker": ["opaque-fixture-marker"]}],
            "components": {"schemas": {"Fixture": {"$ref": decoy.as_uri()}}},
            "webhooks": {"opaque-fixture-marker": {"post": {}}},
            "externalDocs": {"url": url},
        })
        before_decoy = sig(decoy)
        with OpenWatch(decoy) as watch:
            result = check(exe, fixture, data)
            assert result["inline_operations"] == 2
            assert result["direct_path_items"] == 3
            assert result["omitted_path_items_with_ref"] == 1
            assert result["omitted_operation_slots_with_ref"] == 1
            assert result["literal_ref_keys"] == 6
            if watch.fd is not None:
                assert watch.has_open() is False
                # Positive observation control after the CLI has exited.
                assert decoy.read_bytes() == b"not a valid JSON decoy"
                assert watch.has_open() is True
        assert sig(decoy) == before_decoy
        try:
            conn, _ = listener.accept()
        except TimeoutError:
            pass
        else:
            conn.close()
            raise AssertionError("OpenAPI inventory contacted a referenced loopback address")
    return sys.platform == "linux"


def check_bounds(exe, root):
    file = root / "opaque-fixture-marker-input.json"
    report = check(exe, file, document("3.0.4", paths={"/opaque-fixture-marker": {"post": {}}}))
    assert report["openapi_family"] == "3.0" and report["inline_operations"] == 1
    report = check(exe, file, document("3.1.0", components={"schemas": {"A": {"$ref": "opaque-fixture-marker"}}}))
    assert not report["paths_present"] and report["direct_path_items"] == 0
    check(exe, file, document("3.1.2", webhooks={"opaque-fixture-marker": {"post": {}}}))
    check(exe, file, document("3.1.0", paths={}))
    for invalid, reason in [
        (document("3.2.0", paths={}), "supports JSON documents declaring"),
        (b'{"swagger":"2.0","info":{"title":"opaque-fixture-marker","version":"0"},"paths":{}}', "supports JSON documents declaring"),
        (b"openapi: 3.1.0\ninfo: {}\npaths: {}\n", "not a single strict JSON"),
        (document("3.0.4", components={}), "invalid OpenAPI metadata shape"),
        (document("3.1.0", paths={"/x": {"get": False}}), "invalid OpenAPI metadata shape"),
        (b'{"openapi":"3.1.0","duplicate":1,"dupli\\u0063ate":2}', "duplicate JSON object key"),
        (document("3.1.0", paths={}) + b" {}", "not a single strict JSON"),
        (document("3.1.0", paths={}) + b"\xff", "not strict UTF-8"),
        (b"[" * 33 + b"null" + b"]" * 33, "32 JSON container levels"),
        (b"[" + b"null," * 16384 + b"null]", "16384 JSON nodes"),
        (document("3.1.0", paths={f"/p{i}": {} for i in range(257)}), "256 direct path items"),
        (document("3.1.0", paths={f"/p{i}": {method: {} for method in METHODS} for i in range(65)}), "512 direct method slots"),
        (b" " * (LIMIT + 1), "exceeds 512 KiB"),
    ]:
        file.write_bytes(invalid)
        before = sig(file)
        cli(exe, file, reason=reason)
        assert before == sig(file)
    for bad in ("-", "file:/never-opened", "https://example.invalid/opaque-fixture-marker"):
        cli(exe, bad, reason="without links, traversal or a URL")
    cli(exe, file, "opaque-fixture-marker-extra", reason="without options")
    if os.name == "posix":
        link = root / "opaque-fixture-marker-alias.json"
        link.symlink_to(file)
        cli(exe, link, reason="ordinary file")
        directory = root / "inside"
        directory.mkdir()
        (directory / "model.json").write_bytes(document("3.1.0", paths={}))
        alias = root / "opaque-fixture-marker-directory"
        alias.symlink_to(directory, target_is_directory=True)
        cli(exe, alias / "model.json", reason="without links, traversal or a URL")


if __name__ == "__main__":
    executable = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="forma-openapi-oracle-") as temp:
        root = Path(temp).resolve()
        watched = check_inert_references(executable, root)
        check_bounds(executable, root)
    print(f"PASS: actual offline OpenAPI CLI vs independent Python; shape/duplicate/depth/count/byte limits, SHA and mtime, no raw strings or loopback connection; filesystem ref open probe={watched}")
