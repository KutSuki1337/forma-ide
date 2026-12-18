#!/usr/bin/env python3
"""Synthetic Linux PTY + independent Python SQLite oracle for scratch apply."""

import ctypes
import errno
import hashlib
import json
import os
from pathlib import Path
import pty
import re
import select
import sqlite3
import stat
import struct
import subprocess
import sys
import tempfile
import termios
import time


APPROVAL = re.compile(rb"Confirm by typing: (APPLY-SCRATCH-[0-9a-f]{32})")
STAGES = ".forma-cell-scratch-*"
SINGLE_DB = "scratch.sqlite"
NO_PUBLISH = b"scratch copy published as scratch.sqlite; rows_changed=1"


class Terminal:
    def __init__(self, exe, source, out, draft):
        self.master, slave = pty.openpty()
        settings = termios.tcgetattr(slave)
        settings[3] &= ~termios.ECHO
        termios.tcsetattr(slave, termios.TCSANOW, settings)
        self.proc = subprocess.Popen([str(exe), str(source), "apply-cell-to-scratch", str(out), str(draft)],
                                     stdin=slave, stdout=slave, stderr=slave)
        os.close(slave)
        self.transcript = bytearray()
        self.ended = False

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.wait(timeout=2)
        os.close(self.master)

    def _read_some(self, deadline):
        left = deadline - time.monotonic()
        assert left > 0, "scratch CLI did not finish in time"
        if not select.select([self.master], [], [], left)[0]:
            raise AssertionError("scratch CLI did not finish in time")
        try:
            part = os.read(self.master, 16_384)
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            part = b""
        self.transcript.extend(part)
        assert len(self.transcript) <= 132 * 1024
        self.ended = not part

    def approval(self):
        deadline = time.monotonic() + 8
        while not self.ended:
            match = APPROVAL.search(self.transcript)
            if match:
                return bytes(match[1])
            self._read_some(deadline)
        raise AssertionError("scratch CLI did not reach an interactive review")

    def answer(self, text):
        os.write(self.master, text + b"\n")

    def finish(self):
        deadline = time.monotonic() + 8
        while not self.ended:
            self._read_some(deadline)
        return self.proc.wait(timeout=2), bytes(self.transcript)


class SourceWatch:
    """Transient write/sidecar events on the explicitly synthetic source dir."""
    def __init__(self, directory):
        libc = ctypes.CDLL(None, use_errno=True)
        self.fd = libc.inotify_init1(os.O_CLOEXEC | os.O_NONBLOCK)
        assert self.fd >= 0
        mask = 0x2 | 0x4 | 0x8 | 0x40 | 0x80 | 0x100 | 0x200  # modify/attrib/close-write/moves/create/delete
        assert libc.inotify_add_watch(self.fd, os.fsencode(directory), mask) >= 0

    def __enter__(self):
        return self

    def __exit__(self, *_):
        os.close(self.fd)

    def events(self):
        events = []
        fmt = struct.Struct("iIII")
        while True:
            try:
                data = os.read(self.fd, 65536)
            except BlockingIOError:
                return events
            offset = 0
            while offset < len(data):
                _, mask, _, size = fmt.unpack_from(data, offset)
                offset += fmt.size
                name = data[offset:offset + size].split(b"\0", 1)[0]
                offset += size
                events.append((mask, name))


def database(path, sql):
    with sqlite3.connect(path) as con:
        con.executescript(sql)
    con.close()


def signature(path):
    info = path.stat()
    return (hashlib.sha256(path.read_bytes()).digest(), info.st_size, info.st_mtime_ns,
            info.st_ctime_ns, info.st_mode, info.st_ino)


def fixture(folder, *, declared="", extra="", prefix=""):
    parent = folder / "source"
    parent.mkdir(mode=0o700)
    output = folder / "scratch-parent"
    output.mkdir(mode=0o700)
    source = parent / "original fixture.sqlite"
    database(source, prefix + f"CREATE TABLE items(id INTEGER PRIMARY KEY,target {declared},memo);"
             "INSERT INTO items VALUES(1,7,'fixture-sibling-unchanged'),(2,9,'fixture-other-row');" + extra)
    return source, output


def draft(path, *, before=None, new=None, table="items", column="target", keys=None):
    path.write_text(json.dumps([
        "FORMA-SQLITE-CELL-EDIT", 1, table, column,
        keys if keys is not None else [["id", ["integer", "1"]]],
        before if before is not None else ["integer", "7"],
        new if new is not None else ["text", "fixture-proposal-never-logged"],
    ], ensure_ascii=False))
    return path


def row(path, sql):
    con = sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True)
    con.text_factory = bytes
    try:
        return con.execute(sql).fetchall()
    finally:
        con.close()


def leave_source_intact(source, before):
    assert signature(source) == before
    assert list(source.parent.iterdir()) == [source]


def only_candidate(scratch):
    entries = list(scratch.glob(STAGES))
    assert len(entries) == 1
    assert stat.S_IMODE(entries[0].stat().st_mode) == 0o700
    assert sorted(p.name for p in entries[0].iterdir()) == [SINGLE_DB]
    return entries[0] / SINGLE_DB


def succeeded(code, transcript, output):
    assert code == 0 and NO_PUBLISH in transcript
    assert sorted(p.name for p in output.iterdir()) == [SINGLE_DB]
    assert stat.S_IMODE(output.stat().st_mode) == 0o700
    assert stat.S_IMODE((output / SINGLE_DB).stat().st_mode) == 0o600
    assert row(output / SINGLE_DB, "PRAGMA integrity_check") == [(b"ok",)]


def refused(code, transcript, output, reason):
    assert code != 0 and NO_PUBLISH not in transcript
    assert reason in transcript and not output.exists()
    for private in [b"fixture-sibling-unchanged", b"fixture-proposal-never-logged", b"original fixture.sqlite"]:
        assert private not in transcript


def inspect_own_child_source_fds(proc, source):
    """Keep the controlled source lock held until the actual FDs are sampled."""
    deadline = time.monotonic() + 2
    root = Path("/proc") / str(proc.pid)
    expected = os.fspath(source.resolve())
    while time.monotonic() < deadline and proc.poll() is None:
        observed = []
        for entry in (root / "fd").iterdir():
            try:
                if os.readlink(entry) != expected:
                    continue
                flags = next(line for line in (root / "fdinfo" / entry.name).read_text().splitlines() if line.startswith("flags:"))
                observed.append(int(flags.split()[1], 8) & os.O_ACCMODE)
            except FileNotFoundError:
                continue
        # Strict preflight descriptor, strict reader descriptor, native SQLite fd.
        if len(observed) >= 3:
            assert all(flag == os.O_RDONLY for flag in observed)
            return len(observed)
        time.sleep(0.001)
    raise AssertionError("could not observe three source FDs before SQLite busy timeout")


def readonly_source_success(exe, folder):
    source, scratch = fixture(folder)
    output = scratch / "confirmed-copy"
    typed = draft(folder / "draft.json", new=["blob", "00ff80"])
    before = signature(source)
    # Force the copy path to wait after opening the native SQLite source FD.
    # This independent fixture never writes data in its exclusive transaction.
    locker = sqlite3.connect(source)
    locker.execute("BEGIN EXCLUSIVE")
    try:
        with SourceWatch(source.parent) as watch, Terminal(exe, source, output, typed) as term:
            observed = inspect_own_child_source_fds(term.proc, source)
            locker.rollback()
            approval = term.approval()
            assert not output.exists()
            assert row(only_candidate(scratch), "SELECT target FROM items WHERE id=1") == [(7,)]
            term.answer(approval)
            succeeded(*term.finish(), output)
            assert watch.events() == []
    finally:
        locker.close()
    assert row(output / SINGLE_DB, "SELECT id,typeof(target),target,memo FROM items ORDER BY id") == [
        (1, b"blob", b"\x00\xff\x80", b"fixture-sibling-unchanged"), (2, b"integer", 9, b"fixture-other-row"),
    ]
    assert list(scratch.iterdir()) == [output]
    leave_source_intact(source, before)
    return observed


def late_source_companion(exe, folder, suffix):
    source, scratch = fixture(folder)
    output = scratch / "must-not-exist"
    typed = draft(folder / "draft.json")
    before = signature(source)
    locker = sqlite3.connect(source)
    locker.execute("BEGIN EXCLUSIVE")
    companion = Path(str(source) + suffix)
    sentinel = b"independent source companion fixture"
    try:
        with Terminal(exe, source, output, typed) as term:
            inspect_own_child_source_fds(term.proc, source)
            # Native source is already opened; its initial snapshot read is
            # waiting on the independent lock. Test the final companion check.
            time.sleep(0.02)
            companion.write_bytes(sentinel)
            locker.rollback()
            code, transcript = term.finish()
            refused(code, transcript, output, b"selected file or companion state changed")
    finally:
        locker.close()
    assert signature(source) == before and companion.read_bytes() == sentinel
    assert not list(scratch.iterdir())


def wal_refusals(exe, folder):
    parent = folder / "source"
    parent.mkdir(mode=0o700)
    scratch = folder / "scratch-parent"
    scratch.mkdir(mode=0o700)
    source = parent / "original fixture.sqlite"
    output = scratch / "refused"
    typed = draft(folder / "draft.json")
    keeper = sqlite3.connect(source)
    try:
        assert keeper.execute("PRAGMA journal_mode=WAL").fetchone()[0] == "wal"
        keeper.executescript("CREATE TABLE items(id INTEGER PRIMARY KEY,target); INSERT INTO items VALUES(1,7);")
        wal = Path(str(source) + "-wal")
        before = signature(source), signature(wal), sorted(x.name for x in parent.iterdir())
        with Terminal(exe, source, output, typed) as term:
            refused(*term.finish(), output, b"existing companions still require WAL coordination")
        assert (signature(source), signature(wal), sorted(x.name for x in parent.iterdir())) == before
    finally:
        keeper.close()
    before = signature(source)
    assert source.read_bytes()[18:20] == b"\x02\x02"
    with SourceWatch(parent) as watch, Terminal(exe, source, output, typed) as term:
        refused(*term.finish(), output, b"regular -wal/-shm companions are missing")
        assert watch.events() == []
    leave_source_intact(source, before)
    assert not list(scratch.iterdir())


def typed_compound(exe, folder):
    source, scratch = fixture(folder, extra='''CREATE TABLE "Экспонат 'A'"(
        "Ключ" TEXT COLLATE NOCASE, "часть" BLOB, "цель", memo,
        PRIMARY KEY("Ключ" COLLATE BINARY,"часть" DESC)) WITHOUT ROWID;
        INSERT INTO "Экспонат 'A'" VALUES('Upper-угол', x'00ff', NULL, x'01');
        INSERT INTO "Экспонат 'A'" VALUES('upper-угол', x'00ff', 9, x'02');''')
    before = signature(source)
    tests = [
        (["integer", "-9223372036854775808"], b"integer", -(2**63)),
        (["real", "3fc0000000000001"], b"real", struct.unpack(">d", bytes.fromhex("3fc0000000000001"))[0]),
        (["text", "эскиз\0синий"], b"text", "эскиз\0синий".encode()),
        (["text-bytes", "ff0080"], b"text", b"\xff\x00\x80"),
        (["blob", "007f80"], b"blob", b"\x00\x7f\x80"),
    ]
    for i, (replacement, storage, value) in enumerate(tests):
        output = scratch / f"copy-{i}"
        typed = draft(folder / "input.json", table="Экспонат 'A'", column="цель", keys=[
            ["Ключ", ["text", "Upper-угол"]], ["часть", ["blob", "00ff"]],
        ], before=["null"], new=replacement)
        with Terminal(exe, source, output, typed) as term:
            term.answer(term.approval())
            succeeded(*term.finish(), output)
        result = row(output / SINGLE_DB, '''SELECT typeof("цель"), "цель",memo FROM "Экспонат 'A'" ORDER BY "Ключ" COLLATE BINARY''')
        assert result == [(storage, value, b"\x01"), (b"integer", 9, b"\x02")]
    leave_source_intact(source, before)


def set_null(exe, folder):
    source, scratch = fixture(folder)
    output = scratch / "null-copy"
    typed = draft(folder / "draft.json", new=["null"])
    before = signature(source)
    with Terminal(exe, source, output, typed) as term:
        term.answer(term.approval())
        succeeded(*term.finish(), output)
    assert row(output / SINGLE_DB, "SELECT typeof(target),target FROM items ORDER BY id") == [(b"null", None), (b"integer", 9)]
    leave_source_intact(source, before)


def stale_or_transform(exe, folder, variant):
    source, scratch = fixture(folder, declared="INTEGER" if variant == "affinity" else "")
    output = scratch / "refused"
    typed = draft(folder / "draft.json", new=["text", "42"] if variant == "affinity" else None)
    before = signature(source)
    with Terminal(exe, source, output, typed) as term:
        phrase = term.approval()
        candidate = only_candidate(scratch)
        if variant == "same-count":
            old_size = candidate.stat().st_size
            database(candidate, "UPDATE items SET memo='fixture-sibling-UNCHANGED' WHERE id=1")
            assert candidate.stat().st_size == old_size
            assert row(candidate, "SELECT count(*),sum(target) FROM items") == [(2, 16)]
            reason = b"row changed since preview"
        elif variant == "schema":
            cookie = row(candidate, "PRAGMA schema_version")[0][0]
            database(candidate, f"CREATE INDEX synthetic_extra ON items(memo); PRAGMA schema_version={cookie};")
            reason = b"schema changed since preview"
        else:
            reason = b"failed exact typed read-back"
        term.answer(phrase)
        refused(*term.finish(), output, reason)
    assert not list(scratch.iterdir())
    leave_source_intact(source, before)


def competing_publication(exe, folder):
    source, scratch = fixture(folder)
    output = scratch / "same-destination"
    before = signature(source)
    variants = [draft(folder / f"draft-{i}.json", new=["integer", str(i)]) for i in [31, 32]]
    with Terminal(exe, source, output, variants[0]) as a, Terminal(exe, source, output, variants[1]) as b:
        pa, pb = a.approval(), b.approval()
        assert pa != pb and not output.exists()
        a.answer(pa)
        b.answer(pb)
        results = [a.finish(), b.finish()]
    assert sorted(code for code, _ in results) == [0, 1]
    winner = next(i for i, (code, _) in enumerate(results) if code == 0)
    succeeded(*results[winner], output)
    assert b"destination already exists" in results[1-winner][1]
    assert row(output / SINGLE_DB, "SELECT target FROM items ORDER BY id") == [(31+winner,), (9,)]
    assert list(scratch.iterdir()) == [output]
    leave_source_intact(source, before)


def retention(exe, folder, variant):
    source, scratch = fixture(folder)
    output = scratch / "refused"
    typed = draft(folder / "draft.json")
    before = signature(source)
    with Terminal(exe, source, output, typed) as term:
        approval = term.approval()
        candidate = only_candidate(scratch)
        contents = signature(candidate)
        outside = folder / "sentinel"
        outside.write_bytes(b"outside sentinel fixture")
        if variant == "sidecar":
            marker = candidate.with_name(SINGLE_DB + "-journal")
            marker.write_bytes(b"unknown sentinel journal")
        elif variant == "symlink":
            marker = candidate.with_name("external-link")
            marker.symlink_to(outside)
        else:
            marker = candidate.with_name("older-file")
            candidate.rename(marker)
            candidate.write_bytes(b"substituted staged inode fixture")
        term.answer(approval)
        refused(*term.finish(), output, b"companions changed")
    assert outside.read_bytes() == b"outside sentinel fixture"
    if variant == "sidecar":
        assert marker.read_bytes() == b"unknown sentinel journal" and signature(candidate) == contents
    elif variant == "symlink":
        assert marker.is_symlink() and not candidate.exists()
    else:
        assert marker.exists() and candidate.read_bytes() == b"substituted staged inode fixture"
    leave_source_intact(source, before)


def policy_refusals(exe, folder):
    variants = [
        ("CREATE TRIGGER tr AFTER UPDATE ON items BEGIN SELECT 1; END;", b"with triggers"),
        ("ALTER TABLE items ADD COLUMN g GENERATED ALWAYS AS (target+1);", b"generated or hidden"),
        ("CREATE VIRTUAL TABLE search_fixture USING fts5(title);", b"virtual or shadow"),
        ("CREATE TABLE depend(x REFERENCES items(id) ON UPDATE CASCADE);", b"incoming or outgoing foreign keys"),
        ("CREATE INDEX filtered ON items(target) WHERE target>0;", b"partial or expression indexes"),
        ("", b"SQLite refused scratch edit"),
    ]
    for i, (extra, reason) in enumerate(variants):
        work = folder / str(i)
        work.mkdir()
        source, scratch = fixture(work, extra=extra, declared="UNIQUE ON CONFLICT REPLACE" if i == len(variants)-1 else "")
        output = scratch / "refused"
        typed = draft(work / "draft.json", new=["integer", "9"])
        before = signature(source)
        with Terminal(exe, source, output, typed) as term:
            if i == len(variants) - 1:
                term.answer(term.approval())
            refused(*term.finish(), output, reason)
        leave_source_intact(source, before)
        assert not list(scratch.iterdir())

    work = folder / "additional"
    work.mkdir()
    source, scratch = fixture(work)
    typed = draft(work / "draft.json")
    before = signature(source)
    output = scratch / "existing"
    output.mkdir()
    marker = output / "keep.txt"
    marker.write_bytes(b"untouched existing scratch fixture")
    alias = scratch / "symlink"
    alias.symlink_to(output, target_is_directory=True)
    for existing in [output, alias]:
        with Terminal(exe, source, existing, typed) as term:
            code, transcript = term.finish()
            assert code != 0 and b"destination already exists" in transcript and NO_PUBLISH not in transcript
        assert sorted(p.name for p in output.iterdir()) == [marker.name]
        assert marker.read_bytes() == b"untouched existing scratch fixture"
    assert alias.is_symlink()
    new = scratch / "new"
    proc = subprocess.run([str(exe), str(source), "apply-cell-to-scratch", str(new), str(typed)], input=b"n\n", capture_output=True, timeout=7)
    refused(proc.returncode, proc.stderr, new, b"requires a local interactive terminal")
    with Terminal(exe, source, new, typed) as term:
        term.approval()
        term.answer(b"wrong confirmation")
        refused(*term.finish(), new, b"confirmation did not match")
    draft_symlink, draft_fifo = work / "draft-link.json", work / "draft-fifo"
    draft_symlink.symlink_to(typed)
    os.mkfifo(draft_fifo, 0o600)
    for unexpected in [draft_symlink, draft_fifo]:
        with Terminal(exe, source, new, unexpected) as term:
            refused(*term.finish(), new, b"expected an existing ordinary typed draft file")
    assert not list(scratch.glob(STAGES))
    leave_source_intact(source, before)


def main():
    exe = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="forma-scratch-apply-oracle-", dir="/tmp") as temp:
        root = Path(temp)
        count = 0
        def run(test, *args):
            nonlocal count
            count += 1
            folder = root / str(count)
            folder.mkdir(mode=0o700)
            return test(exe, folder, *args)
        observed = run(readonly_source_success)
        for suffix in ["-wal", "-journal"]:
            run(late_source_companion, suffix)
        run(wal_refusals)
        run(typed_compound)
        run(set_null)
        for variant in ["same-count", "schema", "affinity"]:
            run(stale_or_transform, variant)
        run(competing_publication)
        for variant in ["sidecar", "symlink", "replaced"]:
            run(retention, variant)
        run(policy_refusals)
    print(f"PASS: SQLite {sqlite3.sqlite_version}, actual PTY scratch apply, {observed} read-only source FDs, no source write/sidecar events, exact bytes, CAS/rollback, no-clobber race and selective cleanup")


if __name__ == "__main__":
    main()
