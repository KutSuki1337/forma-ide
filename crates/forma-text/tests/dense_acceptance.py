#!/usr/bin/env python3
"""Opt-in Linux dense 10 GiB acceptance; needs >50 GiB free, no network.

  python3 crates/forma-text/tests/dense_acceptance.py --binary target/release/forma-ide

Test artifacts are generated inside a fresh temporary directory and removed.
Set TMPDIR to a volume with enough real space. No arbitrary input is edited.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import resource
import subprocess
import tempfile
import time

GIB = 1024**3
SIZE = 10 * GIB
BLOCK = 1024**2
FLOOR = 30 * GIB
AT = SIZE // 2 - 8
REMOVE = 17
INSERT = "Forma→中🙂\0".encode()
MARKERS = ((0, b"FORMA-BEGIN-v1"), (65_534, b"FRAME-IO-SEAM"),
           (SIZE - 13, b"FORMA-TAIL-v1"))


def check_space(directory, upcoming):
    stat = os.statvfs(directory)
    free = stat.f_bavail * stat.f_frsize
    if free < FLOOR + upcoming:
        raise RuntimeError(f"refusing: {free} free, need {upcoming} and {FLOOR} untouched")


def dense_bytes(path):
    stat = path.stat()
    if stat.st_blocks * 512 < stat.st_size:
        raise RuntimeError(f"fixture is sparse/compressed by visible block accounting: {stat}")
    return stat.st_blocks * 512


def sha(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(BLOCK):
            h.update(chunk)
    return h.hexdigest()


def generate(src):
    source_hash = hashlib.sha256()
    expected = hashlib.sha256()
    with src.open("xb") as f:
        for i in range(SIZE // BLOCK):
            start = i * BLOCK
            end = start + BLOCK
            if (i & 255) == 0:
                check_space(src.parent, SIZE - start + SIZE + 2 * BLOCK)
            payload = bytearray(hashlib.shake_256(b"Forma fixture 10 GiB v1\0" + i.to_bytes(8, "little")).digest(BLOCK))
            for pos, marker in MARKERS:
                a = max(pos, start)
                b = min(pos + len(marker), end)
                if a < b:
                    payload[a-start:b-start] = marker[a-pos:b-pos]
            f.write(payload)
            source_hash.update(payload)
            # Independent streaming oracle, not the editor's spans or output.
            if end <= AT or start >= AT + REMOVE:
                expected.update(payload)
            else:
                if start <= AT < end:
                    expected.update(payload[:AT-start])
                    expected.update(INSERT)
                if end > AT+REMOVE:
                    expected.update(payload[max(0, AT+REMOVE-start):])
        f.flush()
        os.fsync(f.fileno())
    return source_hash.hexdigest(), expected.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--core-test", type=Path, help="Prebuilt release tests/dense.rs harness; cargo otherwise")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    root = Path(__file__).resolve().parents[3]
    seconds = {}
    cli_rss = []
    def action(label, func):
        t = time.monotonic()
        result = func()
        seconds[label] = round(time.monotonic()-t, 3)
        return result

    # Linux wait4 reports the spawned CLI's own peak, not Python, rustc or Cargo.
    def cli(*argv):
        with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as errors:
            child = subprocess.Popen([binary,*map(str,argv)], stdout=output, stderr=errors)
            _, status, usage = os.wait4(child.pid, 0)
            child.returncode = os.waitstatus_to_exitcode(status)
            if child.returncode:
                errors.seek(0)
                raise RuntimeError(errors.read().decode(errors="replace"))
            cli_rss.append(usage.ru_maxrss)
            output.seek(0)
            return output.read()

    with tempfile.TemporaryDirectory(prefix="forma-dense-e2e-") as tmp:
        dir_ = Path(tmp)
        check_space(dir_, 2*SIZE + 2*BLOCK)
        src = dir_ / "generated-10g.bin"
        dst = dir_ / "generated-copy.bin"
        (dir_ / ".owned-fixture").write_bytes(b"Forma dense acceptance fixture v1\n")
        original, expected = action("generate_and_hash_reference_s", lambda: generate(src))
        allocated_in = dense_bytes(src)
        for offset, marker in MARKERS:
            assert cli("inspect",src,offset,len(marker)) == marker
        tail = action("find_tail_from_start_s", lambda: int(cli("find-bytes",src,0,MARKERS[-1][1].hex())))
        assert tail == MARKERS[-1][0]
        check_space(dir_, SIZE + 2*BLOCK)
        action("cli_patch_export_s",lambda:cli("patch-copy",src,dst,AT,REMOVE,INSERT.hex()))
        assert dst.stat().st_size == SIZE-REMOVE+len(INSERT)
        allocated_out = dense_bytes(dst)
        assert cli("inspect",dst,AT,len(INSERT)) == INSERT
        assert int(cli("find-bytes",dst,AT-60,INSERT.hex())) == AT
        assert action("hash_cli_output_s",lambda:sha(dst)) == expected
        assert action("hash_untouched_source_s",lambda:sha(src)) == original
        # Release output storage BEFORE making an in-place replacement.
        dst.unlink()
        check_space(dir_, SIZE + 2*BLOCK)
        env = dict(os.environ, FORMA_DENSE_FIXTURE_DIR=tmp)
        command = ([args.core_test.resolve(strict=True),"--ignored","--nocapture"] if args.core_test
                   else ["cargo","test","--release","--locked","--offline","-p","forma-text",
                         "--test","dense","--","--ignored","--nocapture"])
        action("core_edit_undo_redo_save_reopen_s",lambda:subprocess.run(command,cwd=root,env=env,check=True))
        assert cli("inspect",src,AT,len(INSERT)) == INSERT
        assert action("hash_in_place_save_s",lambda:sha(src)) == expected
        print(json.dumps({"logical_input":SIZE,"physical_input_by_st_blocks":allocated_in,
              "logical_saved":src.stat().st_size,"physical_copy_by_st_blocks":allocated_out,
              "source_sha256":original,"expected_and_two_actual_sha256":expected,
              "cli_peak_rss_kib_max":max(cli_rss),"harness_self_rss_kib":resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
              "seconds_single_run":seconds},indent=2),flush=True)

if __name__ == "__main__":
    main()
