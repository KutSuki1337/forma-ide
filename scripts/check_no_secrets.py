#!/usr/bin/env python3
"""Check staged content and selected Git history; never print a matched value."""
import argparse
import re
import subprocess
import sys
from pathlib import PurePosixPath

RULES = {
    "private key": rb"-----BEGIN (?:OPENSSH |RSA |EC |DSA |ENCRYPTED )?PRIVATE KEY-----",
    "GitHub token": rb"\b(?:gh[pousr]_[A-Za-z0-9]{28,}|github_pat_[A-Za-z0-9_]{40,})\b",
    "provider token": rb"\b(?:sk-(?:proj-|ant-|or-v1-)?[A-Za-z0-9_-]{26,}|AIza[A-Za-z0-9_-]{34,}|xox[baprs]-[A-Za-z0-9-]{20,})\b",
    "AWS access key ID": rb"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b",
    "hard-coded credential": rb"""(?i)\b(?:api[_-]?key|client[_-]?secret|password|access[_-]?token)\s*[:=]\s*['"][A-Za-z0-9!@#$%^&*_/+.=-]{24,}['"]""",
    "embedded URL credential": rb"\b(?:https?|postgres(?:ql)?|mysql)://[^\s/@:]+:[^\s/@]+@[^\s/]+",
}
PATTERNS = [(name, re.compile(pattern)) for name, pattern in RULES.items()]
MAX_BYTES = 16 * 1024 * 1024
FORBIDDEN_SUFFIX = {".pem", ".key", ".p12", ".pfx", ".dmp", ".core"}
FORBIDDEN_PART = {".credentials", ".local-profile", "target", "node_modules", ".ssh"}

def git(*args):
    return subprocess.check_output(["git", *args])

def index_paths():
    for record in git("ls-files", "-s", "-z").split(b"\0"):
        if not record:
            continue
        meta, name = record.split(b"\t", 1)
        mode, digest, stage = meta.decode().split()
        if stage != "0":
            raise ValueError(f"unmerged index path: {name!r}")
        yield mode, digest, name

def path_denied(name):
    parts = PurePosixPath(name).parts
    return (name.lower().endswith((".md", ".markdown"))
            or parts[0].lower() == "docs"
            or any(part in FORBIDDEN_PART for part in parts)
            or name.endswith(("-wal", "-shm"))
            or any(part.startswith(".env") and part != ".env.example" for part in parts)
            or PurePosixPath(name).suffix in FORBIDDEN_SUFFIX)

def history_paths(rev):
    for line in git("log", "--format=%H", rev).decode().splitlines():
        for record in git("ls-tree", "-r", "-z", line).split(b"\0"):
            if not record:
                continue
            meta, name = record.split(b"\t", 1)
            mode, kind, digest = meta.decode().split()
            if kind != "blob":
                raise ValueError(f"unreviewed object type {kind}: {name!r}")
            yield mode, digest, name

def check(groups):
    failures = []
    cached = {}
    paths = set()
    for group in groups:
        for mode, digest, raw_name in group:
            name = raw_name.decode("utf-8", "backslashreplace")
            if (mode, digest, name) in paths:
                continue
            paths.add((mode, digest, name))
            if mode not in ("100644", "100755") or path_denied(name):
                failures.append((name, "unreviewed file mode or private documentation/credential/artifact path"))
                continue
            if digest not in cached:
                size = int(git("cat-file", "-s", digest))
                if size > MAX_BYTES:
                    cached[digest] = ["large blob requires manual review"]
                else:
                    blob = git("cat-file", "blob", digest)
                    cached[digest] = [label for label, pattern in PATTERNS if pattern.search(blob)]
            failures.extend((name, label) for label in cached[digest])
    for name, label in failures:
        print(f"{name!a}: {label}", file=sys.stderr)
    print(f"Checked {len(paths)} revision/path pairs; {len(cached)} unique file blobs; {len(failures)} findings.")
    return bool(failures)

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--history", action="append", default=[], choices=("HEAD", "origin/main"))
    opts = parser.parse_args()
    sys.exit(check([index_paths(), *(history_paths(rev) for rev in opts.history)]))
