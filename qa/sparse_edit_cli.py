#!/usr/bin/env python3
"""Check sparse-file search and edited export through the release CLI."""

import argparse
from dataclasses import dataclass
import errno
import hashlib
import json
import os
from pathlib import Path
import platform
import resource
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True
from sparse_cli import GIB, MIB, cap_child_memory, write_fixture

# Bound the independent oracle and stop a broken export before it fills the disk.
MAX_DATA = 32 * MIB
TIMEOUT = 45


@dataclass
class Image:
    """Sparse byte oracle: independently photographed data extents; all other bytes are zero."""

    size: int
    regions: list[tuple[int, bytes]]

    @classmethod
    def from_disk(cls, path):
        st = path.stat()
        if st.st_blocks * 512 > MAX_DATA:
            raise RuntimeError(f"{path.name}: allocated {st.st_blocks * 512} bytes")
        observed = []
        total = 0
        with path.open("rb") as source:
            fd = source.fileno()
            offset = 0
            while offset < st.st_size:
                try:
                    first = os.lseek(fd, offset, os.SEEK_DATA)
                except OSError as error:
                    if error.errno == errno.ENXIO:
                        break  # Linux promises a hole through EOF.
                    raise
                end = os.lseek(fd, first, os.SEEK_HOLE)
                length = end - first
                total += length
                if length <= 0 or first < offset or end > st.st_size or total > MAX_DATA:
                    raise RuntimeError("Filesystem did not expose a bounded sparse-extent map")
                data = os.pread(fd, length, first)
                if len(data) != length:
                    raise RuntimeError("Fixture changed during independent read")
                observed.append((first, data))
                offset = end
        return cls(st.st_size, observed)

    def updated(self, offset, remove, insert):
        end = offset + remove
        delta = len(insert) - remove
        if not (0 <= offset <= end <= self.size):
            raise ValueError(f"Bad QA reference edit {offset}, {remove}, {self.size}")
        new = []
        for pos, original in self.regions:
            region_end = pos + len(original)
            if pos < offset:
                new.append((pos, original[:min(region_end, offset) - pos]))
            if region_end > end:
                kept_start = max(pos, end)
                new.append((kept_start + delta, original[kept_start - pos:]))
        if insert:
            new.append((offset, insert))
        return Image(self.size + delta, sorted(new))

    def window(self, offset, length):
        end = min(offset + length, self.size)
        image = bytearray(end - offset)
        for pos, data in self.regions:
            first = max(pos, offset)
            last = min(pos + len(data), end)
            if first < last:
                image[first - offset:last - offset] = data[first - pos:last - pos]
        return bytes(image)


def verify_entire_logical_file(path, expected):
    actual = Image.from_disk(path)
    if actual.size != expected.size:
        raise RuntimeError(f"{path.name}: logical length {actual.size}, expected {expected.size}")
    # OS-proven holes absent from both extent sets contain only zeros. Check every
    # other byte, including padding before/after any edits or newly allocated block.
    ranges = sorted((pos, pos + len(payload))
                    for pos, payload in actual.regions + expected.regions)
    merged = []
    for first, last in ranges:
        if merged and first <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(last, merged[-1][1]))
        else:
            merged.append((first, last))
    total = 0
    for first, last in merged:
        for pos in range(first, last, 64 * 1024):
            length = min(last - pos, 64 * 1024)
            if actual.window(pos, length) != expected.window(pos, length):
                raise RuntimeError(f"{path.name}: differs in logical interval {pos}..{pos + length}")
            total += length
    return {
        "logical_bytes": actual.size,
        "compared_data_bytes": total,
        "zero_by_sparse_extent_map_bytes": actual.size - total,
        "allocated_bytes": path.stat().st_blocks * 512,
    }


def run_quota_guarded(binary, arguments, directory, expected_code):
    command = [str(binary), *map(str, arguments)]
    deadline = time.monotonic() + TIMEOUT
    started = time.monotonic()
    proc = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            preexec_fn=cap_child_memory)
    try:
        # Scan the QA fixture directory, including any in-progress temp files.
        while True:
            try:
                stdout, stderr = proc.communicate(timeout=0.1)
                break
            except subprocess.TimeoutExpired:
                if time.monotonic() >= deadline:
                    raise RuntimeError(f"Timed out: {arguments[0]}")
                allocated = 0
                for path in directory.iterdir():
                    try:
                        allocated += path.stat().st_blocks * 512
                    except FileNotFoundError:
                        continue
                if allocated > MAX_DATA:
                    raise RuntimeError("Sparse export exceeded fixture disk guard")
        if ((expected_code is None and proc.returncode == 0)
                or (expected_code is not None and proc.returncode != expected_code)):
            tail = stderr.decode("utf-8", "replace")[-2000:]
            raise RuntimeError(f"{arguments[0]} exited {proc.returncode}: {tail}")
        return stdout, round((time.monotonic() - started) * 1000, 3)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.communicate(timeout=5)


def verify_find(binary, directory, file, image, needle, start, span):
    # All actual matches are close to START; a failed near-EOF search is likewise bounded.
    found = image.window(start, span).find(needle)
    expected_code = 0 if found >= 0 else 1
    expected_text = f"{start + found}\n".encode() if found >= 0 else b""
    if found < 0 and start + span < image.size:
        raise RuntimeError("Only assert absence if the independent oracle searched through EOF")
    payload, elapsed = run_quota_guarded(
        binary, ["find-bytes", file, start, needle.hex()], directory, expected_code,
    )
    if payload != expected_text:
        raise RuntimeError(f"find-bytes returned {payload!r}, expected {expected_text!r}")
    return {"start": start, "needle_hex": needle.hex(), "offset": start + found if found >= 0 else None,
            "returncode": expected_code, "elapsed_ms": elapsed}


def verify_patch(binary, directory, file, dest, image, offset, remove, insert, name):
    payload, elapsed = run_quota_guarded(
        binary, ["patch-copy", file, dest, offset, remove, insert.hex()], directory, 0,
    )
    if payload:
        raise RuntimeError(f"Unexpected patch-copy stdout: {payload!r}")
    expected = image.updated(offset, remove, insert)
    source_evidence = verify_entire_logical_file(file, image)
    dest_evidence = verify_entire_logical_file(dest, expected)
    read_start = max(0, offset - 32)
    count = min(expected.size - read_start, 96)
    observed, _ = run_quota_guarded(
        binary, ["inspect", dest, read_start, count], directory, 0,
    )
    if observed != expected.window(read_start, count):
        raise RuntimeError("Reopened patch-copy output disagreed via inspect")
    return expected, {
        "edit": name, "offset": offset, "deleted": remove, "inserted": len(insert),
        "returncode": 0, "source_unchanged": source_evidence,
        "destination": dest_evidence, "reopen_byte_probe_sha256": hashlib.sha256(observed).hexdigest(),
        "elapsed_ms": elapsed,
    }


def exercise(binary, directory, size):
    original, added, deleted, edited = [
        directory / f"{name} sample.bin" for name in ("source", "insert", "delete", "replace")
    ]
    metadata = write_fixture(original, size)
    image = Image.from_disk(original)
    search = verify_find(binary, directory, original, image, b"\x00cross-mebibyte\x00\xff",
                         MIB - 64, 128)
    new_bytes = b"\x00" + "FORMA 新しい правка".encode() + b"\x00"
    # Split the first multi-byte Cyrillic codepoint: this is a raw-byte mode.
    split_at = 4096 - 7 + len(b"boundary: ") + 1
    after_add, add = verify_patch(binary, directory, original, added, image, split_at, 0,
                                  new_bytes, "insert_across_utf8_codepoint")
    found = verify_find(binary, directory, added, after_add, new_bytes, split_at - 7, 96)
    mid = size // 2 + len(new_bytes) - 6
    after_del, delete = verify_patch(binary, directory, added, deleted, after_add,
                                     mid, 14, b"", "delete_near_middle")
    near_eof = after_del.size - 23
    after_rep, replace = verify_patch(binary, directory, deleted, edited, after_del,
                                    near_eof, 8, b"\xff\x00\x0d", "replace_near_eof")
    not_found = verify_find(binary, directory, edited, after_rep, b"not present",
                            after_rep.size - 128, 128)
    run_quota_guarded(binary, ["patch-copy", original, edited, 0, 0, "01"], directory, None)
    verify_entire_logical_file(edited, after_rep)
    return {
        "source_fixture": metadata,
        "edits": [add, delete, replace],
        "searches": [search, found, not_found],
        "existing_destination_survived_rejected_overwrite": True,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/forma-ide"))
    parser.add_argument("--sizes-gib", type=int, nargs="+", default=[10, 100, 101])
    parser.add_argument("--fixture-parent", type=Path)
    args = parser.parse_args()
    if sys.platform != "linux" or not hasattr(os, "SEEK_HOLE"):
        parser.error("Linux with filesystem SEEK_DATA / SEEK_HOLE support is required")
    if any(size < 1 for size in args.sizes_gib):
        parser.error("each fixture must be at least 1 GiB")
    binary = args.binary.resolve(strict=True)
    records = []
    for gib in args.sizes_gib:
        with tempfile.TemporaryDirectory(
            prefix=f"forma-qa-patch-{gib}-", dir=args.fixture_parent,
        ) as directory:
            records.append(exercise(binary, Path(directory), gib * GIB))
    peak_rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss * 1024
    if peak_rss > 256 * MIB:
        raise RuntimeError(f"CLI child used {peak_rss} bytes RSS (limit 256 MiB)")
    with binary.open("rb") as executable:
        binary_sha = hashlib.file_digest(executable, "sha256").hexdigest()
    print(json.dumps({
        "name": "Linux sparse file CLI edit and find",
        "scope": "Sparse byte-mode exported copies; no UI edit, dense data, or indexing assertion.",
        "platform": platform.platform(),
        "binary_sha256": binary_sha,
        "child_peak_rss_bytes": peak_rss,
        "fixtures": records,
    }, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"QA failed: {error}", file=sys.stderr)
        raise SystemExit(1) from error
