#!/usr/bin/env python3
"""Exercise the compiled Forma CLI against real sparse files (Linux)."""

import argparse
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

GIB = 1024**3
MIB = 1024**2
INSPECT_TIMEOUT = 30
SPARSE_LIMIT = 4 * MIB


def cap_child_memory():
    """Make an accidental eager read fail without exhausting the QA machine."""
    _, hard = resource.getrlimit(resource.RLIMIT_AS)
    soft = 768 * MIB
    if hard != resource.RLIM_INFINITY:
        soft = min(soft, hard)
    resource.setrlimit(resource.RLIMIT_AS, (soft, hard))


def write_fixture(path, size):
    markers = {
        0: b"\xEF\xBB\xBF// Forma sparse fixture\r\n",
        4096 - 7: "boundary: строки → 界\n".encode(),
        1024**2 - 9: b"\x00cross-mebibyte\x00\xff",
        size // 2 - 9: "middle: Середина 中间".encode(),
        size - 37: bytes(range(37)),
    }
    with path.open("xb") as file:
        file.truncate(size)
        for offset, payload in markers.items():
            file.seek(offset)
            file.write(payload)
        file.flush()
        os.fsync(file.fileno())
    st = path.stat()
    if st.st_size != size or st.st_blocks * 512 > SPARSE_LIMIT:
        raise RuntimeError(f"Fixture is not sparse: {st.st_size=}, {st.st_blocks=}")
    return {"size_bytes": st.st_size, "allocated_bytes": st.st_blocks * 512}


def run_probe(executable, path, source, offset, length, label):
    # os.pread is an independent byte-for-byte reference, not Forma's lexer/index.
    expected = os.pread(source, length, offset)
    if len(expected) != length:
        raise RuntimeError(f"Test fixture unexpectedly ended at {offset}")
    started = time.monotonic()
    proc = subprocess.run(
        [str(executable), "inspect", str(path), str(offset), str(length)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
        timeout=INSPECT_TIMEOUT,
        preexec_fn=cap_child_memory,
    )
    elapsed = time.monotonic() - started
    if proc.returncode != 0:
        details = proc.stderr.decode(errors="replace")[-2000:]
        raise RuntimeError(f"{label}: Forma exited {proc.returncode}: {details}")
    if proc.stdout != expected:
        raise RuntimeError(
            f"{label}: read at {offset}+{length} returned {proc.stdout[:96].hex()}, "
            f"expected {expected[:96].hex()} (lengths {len(proc.stdout)} vs. {length})"
        )
    return {
        "probe": label,
        "offset": offset,
        "length": length,
        "returncode": proc.returncode,
        "sha256": hashlib.sha256(proc.stdout).hexdigest(),
        "elapsed_ms": round(elapsed * 1000, 3),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/forma-ide"))
    parser.add_argument("--sizes-gib", type=int, nargs="+", default=[10, 100, 101])
    parser.add_argument("--fixture-parent", type=Path)
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("Linux is required to validate sparse allocation and RSS units")
    if any(size < 1 for size in args.sizes_gib):
        parser.error("each fixture must be at least 1 GiB")
    binary = args.binary.resolve(strict=True)
    records = []
    with tempfile.TemporaryDirectory(
        prefix="forma-qa-sparse-", dir=args.fixture_parent
    ) as directory:
        for size_gib in args.sizes_gib:
            size = size_gib * GIB
            path = Path(directory) / f"sparse-{size_gib}GiB.bin"
            record = write_fixture(path, size)
            probes = [
                (0, 32, "start"),
                (4064, 96, "4KiB-boundary"),
                (MIB - 32, 96, "1MiB-boundary"),
                (size // 4 + 17, 128, "unwritten-hole"),
                (size // 2 - 32, 96, "middle"),
                (size - 96, 96, "end-at-eof"),
            ]
            with path.open("rb") as source:
                record["reads"] = [
                    run_probe(binary, path, source.fileno(), *probe) for probe in probes
                ]
            records.append(record)
            path.unlink()  # Only QA's newly created fixture in its temporary directory.
    peak_rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss * 1024
    if peak_rss > 256 * MIB:
        raise RuntimeError(f"inspect child used {peak_rss} bytes RSS (limit 256 MiB)")
    with binary.open("rb") as exe:
        digest = hashlib.file_digest(exe, "sha256").hexdigest()
    print(json.dumps({
        "name": "Linux sparse file CLI smoke",
        "platform": platform.platform(),
        "binary_sha256": digest,
        "child_peak_rss_bytes": peak_rss,
        "scope": "Sparse byte-range reads; not populated-file editing nor the GUI benchmark.",
        "fixtures": records,
    }, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"QA failed: {error}", file=sys.stderr)
        raise SystemExit(1) from error
