#!/usr/bin/env python3
"""Independent Python JSON oracle for the actual offline Forma Postman CLI."""

import argparse
from collections import Counter, deque
import ctypes
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


SCHEMA = "https://schema.getpostman.com/json/collection/v2.1.0/collection.json"
METHODS = "GET HEAD POST PUT DELETE CONNECT OPTIONS TRACE PATCH COPY LINK UNLINK PURGE LOCK UNLOCK PROPFIND VIEW".split()
OPAQUE = "opaque-postman-fixture-marker"
MAX_DOCUMENT = 512 * 1024


def decoded(data):
    def strict_pairs(pairs):
        result = dict(pairs)
        if len(result) != len(pairs):
            raise ValueError("duplicate member")
        return result

    return json.loads(data.decode("utf-8", "strict"), object_pairs_hook=strict_pairs)


def references_in(doc):
    pending = deque([doc])
    count = 0
    while pending:
        value = pending.popleft()
        if isinstance(value, dict):
            count += "$ref" in value
            pending.extend(value.values())
        elif isinstance(value, list):
            pending.extend(value)
    return count


def expected(data):
    doc = decoded(data)
    pending = deque(doc["item"])
    visited, folders, string_forms = 0, 0, 0
    status = Counter()
    methods = dict.fromkeys(METHODS, 0)
    omitted = dict.fromkeys(("not_object", "unknown_kind", "ambiguous_kind", "malformed_folder",
                             "malformed_request", "reference"), 0)
    while pending:
        entry = pending.popleft()
        visited += 1
        if not isinstance(entry, dict):
            omitted["not_object"] += 1
            continue
        kinds = {"item", "request"} & entry.keys()
        if len(kinds) > 1:
            omitted["ambiguous_kind"] += 1
        elif "$ref" in entry:
            omitted["reference"] += 1
        elif kinds == {"item"}:
            if isinstance(entry["item"], list):
                folders += 1
                pending.extend(entry["item"])
            else:
                omitted["malformed_folder"] += 1
        elif kinds == {"request"}:
            request = entry["request"]
            if isinstance(request, str):
                string_forms += 1
                methods["GET"] += 1
            elif not isinstance(request, dict):
                omitted["malformed_request"] += 1
            elif "$ref" in request:
                omitted["reference"] += 1
            elif "method" not in request:
                status["missing"] += 1
            elif not isinstance(request["method"], str):
                status["non_string"] += 1
            elif request["method"] in methods:
                methods[request["method"]] += 1
            else:
                status["unrecognized"] += 1
        else:
            omitted["unknown_kind"] += 1
    requests = sum(status.values()) + sum(methods.values())
    assert visited == folders + requests + sum(omitted.values())
    return {
        "format": "forma-postman-metadata", "version": 1,
        "collection_format": "2.1.0", "document_bytes": len(data),
        "visited_items": visited, "folders": folders, "requests": requests,
        "string_form_requests": string_forms, "requests_by_method": methods,
        "object_requests_without_method": status["missing"],
        "object_requests_with_non_string_method": status["non_string"],
        "object_requests_with_unrecognized_method": status["unrecognized"],
        "omitted_items": omitted, "literal_ref_keys": references_in(doc),
        "references_resolved": False, "collection_imported": False, "requests_executed": False,
    }


def cli(exe, path, *extra, reason=None):
    result = subprocess.run([str(exe), "inspect-postman", str(path), *extra], input=OPAQUE.encode(),
                            capture_output=True, timeout=6, check=False)
    assert OPAQUE.encode() not in result.stdout + result.stderr
    if reason is not None:
        assert result.returncode != 0 and not result.stdout
        assert reason.encode() in result.stderr
        return None
    assert result.returncode == 0 and not result.stderr
    assert 0 < len(result.stdout) <= 4096
    assert result.stdout.endswith(b"\n") and len(result.stdout.splitlines()) == 1
    return json.loads(result.stdout)


def signature(path):
    meta = path.stat()
    return (hashlib.sha256(path.read_bytes()).digest(), meta.st_mtime_ns,
            meta.st_ctime_ns, meta.st_ino, meta.st_size, meta.st_mode)


def document(items, *, schema=SCHEMA, **extra):
    return json.dumps({"info": {"name": f"Проверка {OPAQUE}", "schema": schema}, "item": items, **extra},
                      ensure_ascii=False).encode()


def check(exe, path, body, *, reason=None):
    path.write_bytes(body)
    before = signature(path)
    observed = cli(exe, path, reason=reason)
    assert signature(path) == before
    if reason is None:
        assert expected(body) == observed
    return observed


class OpenWatch:
    """Independent, Linux-only IN_OPEN probe on a synthetic, unselected file."""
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


def check_shapes_and_non_disclosure(exe, root):
    decoy = root / f"{OPAQUE}-unselected.json"
    decoy.write_bytes(b"not a collection")
    fixture = root / f"{OPAQUE}-selected.json"
    opaque_url = f"https://example.invalid/{OPAQUE}"
    nested = [
        {"name": f"猫 {OPAQUE}", "request": {"method": "POST", "url": {"raw": opaque_url},
                                          "header": [{"key": "X-Fixture-Label", "value": OPAQUE}],
                                          "description": OPAQUE,
                                          "body": {"mode": "raw", "raw": OPAQUE, "$ref": decoy.as_uri()}}},
        {"request": opaque_url},
        {"request": {"method": "get"}},
        {"request": {"method": f"CUSTOM-{OPAQUE}"}},
        {"request": {"method": None}},
        {"request": {"url": opaque_url}},
    ]
    body = document([
        {"name": f"папка {OPAQUE}", "item": nested + [{"item": []}],
         "event": [{"listen": "test", "script": {"exec": [f"throw '{OPAQUE}';"]}}]},
        {"request": {"method": "TRACE"}, "response": [{"description": OPAQUE,
                                                     "originalRequest": {"method": "HEAD"}}]},
        {"item": [{"request": {"method": "DELETE"}}], "request": {"method": "DELETE"}},
        {"$ref": decoy.name, "item": [{"request": {"method": "DELETE"}}]},
        {"request": {"$ref": opaque_url, "method": "DELETE"}},
        {"item": False}, {"request": []}, "not an object", {"name": OPAQUE},
    ], variable=[{"key": OPAQUE, "value": OPAQUE}], auth={"type": "noauth", "detail": OPAQUE},
        extension={"$ref": decoy.as_uri(), "descriptive_text": OPAQUE})
    before_decoy = signature(decoy)
    with OpenWatch(decoy) as watch:
        report = check(exe, fixture, body)
        assert report["requests"] == 7 and report["folders"] == 2
        assert report["requests_by_method"]["GET"] == report["requests_by_method"]["POST"] == 1
        assert report["requests_by_method"]["TRACE"] == 1
        assert report["requests_by_method"]["HEAD"] == report["requests_by_method"]["DELETE"] == 0
        assert report["literal_ref_keys"] == 4
        if watch.fd is not None:
            assert watch.has_open() is False
            # Positive control after the CLI has closed its selected input.
            assert decoy.read_bytes() == b"not a collection"
            assert watch.has_open() is True
    assert signature(decoy) == before_decoy


def check_bounds_and_refusals(exe, root):
    fixture = root / f"{OPAQUE}-bounds.json"
    good = document([])
    check(exe, fixture, good)
    check(exe, fixture, document([], schema=SCHEMA.replace("https://", "http://")))
    check(exe, fixture, document([{"request": {"method": value}} for value in METHODS]))
    check(exe, fixture, document([None] * 1024))
    check(exe, fixture, good + b" " * (MAX_DOCUMENT - len(good)))
    folders = []
    for _ in range(12):
        folders = [{"item": folders}]
    check(exe, fixture, document(folders))
    assert good.endswith(b"[]}")
    duplicates = [
        b'{"info":{},"in\\u0066o":{}}',
        good[:-3] + br'[{"item":[],"it\u0065m":[]}]}',
        good[:-1] + br',"extension":{"a":0,"\u0061":1}}',
        good[:-1] + br',"extension":{"\uD83D\uDE00":1,"\ud83d\ude00":2}}',
    ]
    for duplicate in duplicates:
        try:
            decoded(duplicate)
        except ValueError:
            pass
        else:
            raise AssertionError("oracle failed to see duplicate member")
        check(exe, fixture, duplicate, reason="duplicate JSON object key")
    for body, reason in [
        (document([], schema=SCHEMA.replace("2.1.0", "2.0.0")), "recognized v2.1"),
        (document([], schema=SCHEMA.replace("2.1.0", "3.0.0")), "recognized v2.1"),
        (document([], schema=SCHEMA.replace("schema.getpostman.com", "example.invalid")), "recognized v2.1"),
        (document([], schema=f"{SCHEMA}?{OPAQUE}"), "recognized v2.1"),
        (document({}), "invalid Postman collection envelope"),
        (json.dumps({"collection": json.loads(good)}).encode(), "invalid Postman collection envelope"),
        (document([], **{"$ref": OPAQUE}), "invalid Postman collection envelope"),
        (good + b" {}", "not a single strict JSON"),
        (good + b"\x00", "not a single strict JSON"),
        (good + b"\xff", "not strict UTF-8"),
        (b"", "not a single strict JSON"),
        (b"[" * 33 + b"0" + b"]" * 33, "32 JSON container levels"),
        (document([], extra_nodes=[None] * 16384), "16384 JSON nodes"),
        (document([False] * 1025), "1024 inspected item slots"),
        (document([{"item": folders}]), "12 inspected folder levels"),
        (b" " * (MAX_DOCUMENT + 1), "exceeds 512 KiB"),
    ]:
        check(exe, fixture, body, reason=reason)
    fixture.write_bytes(good)
    for path in ("-", f"file:/{OPAQUE}", f"https://example.invalid/{OPAQUE}", root / "sub" / ".." / fixture.name):
        cli(exe, path, reason="without links, traversal or a URL")
    cli(exe, fixture, OPAQUE, reason="without options")
    if os.name == "posix":
        link = root / f"{OPAQUE}-leaf.json"
        link.symlink_to(fixture)
        cli(exe, link, reason="ordinary file")
        link.unlink()
        os.link(fixture, link)
        cli(exe, link, reason="ordinary file")
        link.unlink()
        sub = root / "sub"
        sub.mkdir()
        (sub / "data.json").write_bytes(good)
        link.symlink_to(sub, target_is_directory=True)
        cli(exe, link / "data.json", reason="without links, traversal or a URL")
        fifo = root / f"{OPAQUE}-special.json"
        os.mkfifo(fifo)
        cli(exe, fifo, reason="ordinary file")


def assert_postman_help_text(text):
    entry, = (line.split(maxsplit=1)[1] for line in text.splitlines()
              if line.split()[:1] == ["inspect-postman"])
    normalized = " ".join(entry.casefold().split())
    sentences = re.split(r"(?<=[.!?])\s+", normalized)
    supported = next((s for s in sentences if re.search(r"\bv2\.1(?:\.0)?\b(?!\.\d)", s)), "")
    rejected = next((s for s in sentences if re.search(r"\bv3\b", s)), "")
    assert re.search(r"\bone\b", supported)
    assert all(term in supported for term in ("selected", "json", "export"))
    assert all(term in normalized for term in ("512 kib", "counts", "import", "execution"))
    assert "native git" in rejected and "yaml" in rejected
    assert re.search(r"\bdirector(?:y|ies)\b", rejected)
    assert any(term in rejected for term in ("not supported", "unsupported", "does not open", "cannot open"))


def check_postman_help(exe):
    result = subprocess.run([str(exe), "--help"], capture_output=True,
                            encoding="utf-8", timeout=6, check=False)
    assert result.returncode == 0 and not result.stderr
    assert_postman_help_text(result.stdout)


def check_native_git_directory_refusal(exe, root):
    directory = root / f"{OPAQUE}-native-git"
    directory.mkdir()
    child = directory / "definition.yaml"
    child.write_text(f"info:\n  name: {OPAQUE}\n", encoding="utf-8")
    with OpenWatch(child) as watch:
        result = subprocess.run([str(exe), "inspect-postman", str(directory)],
                                capture_output=True, timeout=6, check=False)
        assert result.returncode != 0 and not result.stdout
        assert result.stderr.splitlines() == [
            b"forma-http: Postman fixture must be an ordinary file without aliases",
        ]
        if watch.fd is not None:
            assert watch.has_open() is False
            # Positive control: open (do not read) the child after the CLI exits.
            with child.open("rb"):
                pass
            assert watch.has_open() is True


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--skip-help-check", action="store_true",
                        help="run the fixture and refusal checks on a previously built CLI")
    args = parser.parse_args()
    executable = args.binary.resolve(strict=True)
    if not args.skip_help_check:
        check_postman_help(executable)
    with tempfile.TemporaryDirectory(prefix="forma-postman-oracle-") as temp:
        root = Path(temp).resolve()
        check_shapes_and_non_disclosure(executable, root)
        check_bounds_and_refusals(executable, root)
        check_native_git_directory_refusal(executable, root)
    print("PASS: actual offline Postman CLI vs independent Python; exact counts, static refusals, "
          "SHA/mtime/ctime/identity, no opaque values; reference and YAML directory child open probes="
          f"{sys.platform == 'linux'}; executable help contract checked={not args.skip_help_check}")
