#!/usr/bin/env python3
"""Verify the native read-only hex viewer on true sparse files (Linux X11)."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True
from native_x11 import Desktop, invoke, require, wait_until
from sparse_cli import GIB, write_fixture
from sparse_edit_cli import Image, verify_entire_logical_file


class HexDesktop(Desktop):
    def phase(self, name):
        self.report["hex_case"]["phase"] = name

    def process_failure(self, kind):
        meta = self.report["hex_case"]
        meta["exit_kind"] = kind
        if self.app is not None and self.app.poll() is not None:
            meta["exit_code"] = self.app.returncode
        # Scan the private log locally, never copy a raw line/value into CI.
        try:
            text = self.log.read_text(encoding="utf-8", errors="replace")[-4096:].lower()
        except (AttributeError, OSError):
            text = ""
        tests = (
            ("x11_reset", ("connection reset", "x connection to", "x server shutdown")),
            ("x11_display", ("x11 error", "failed to open display", "x11 connection",
                             "connection refused", "os error 111", "display is not set")),
            ("xkb", ("xkbcommon", "xkb extension", "keymap")),
            ("frame_present", ("failed to draw image", "surface lost", "swapchain")),
            ("file_io", ("file operation", "input/output error", "os error 5")),
            ("rust_panic", ("panicked at", "thread 'main' panicked")),
        )
        meta["stderr_class"] = next(
            (label for label, fragments in tests if any(fragment in text for fragment in fragments)),
            "app_message" if text else "empty",
        )

    def assert_alive(self):
        try:
            return super().assert_alive()
        except RuntimeError:
            self.process_failure("early_exit")
            raise

    def close(self, window):
        self.phase("clean_close")
        try:
            super().close(window)
        except (OSError, RuntimeError, subprocess.SubprocessError):
            self.process_failure("clean_close")
            raise

    def jump(self, address):
        self.keys("ctrl+g", "ctrl+a")
        self.type_text(address)
        self.keys("Return")

    def copy_byte(self, offset, expected, method):
        # A stale clipboard owner is not evidence that the viewer copied anything.
        self.set_clipboard(f"Forma QA clipboard sentinel for {offset} / {method}")
        start = time.monotonic()
        encoded = expected.hex().upper().encode()
        next_copy = start

        def copy_result():
            nonlocal next_copy
            self.assert_alive()
            if time.monotonic() >= next_copy:
                # A distant page may still be loading. Copy is idempotent and
                # limits retries while waiting for the real value.
                self.keys("ctrl+c")
                next_copy = time.monotonic() + 0.25
            return invoke("xclip", "-selection", "clipboard", "-target", "UTF8_STRING",
                          "-out", timeout=3).stdout == encoded

        wait_until(f"viewer copied the OS-visible byte {encoded.decode()} at {offset}",
                   copy_result)
        self.report["copied_bytes"].append({
            "offset": offset, "hex": encoded.decode(), "method": method,
            "elapsed_copy_ms": round((time.monotonic() - start) * 1000, 3),
        })


def exercise(binary, out, fixture_parent, size_gib, renderer, report):
    report["hex_case"] = {"fixture": "sparse", "gib": size_gib, "phase": "fixture"}
    with tempfile.TemporaryDirectory(
        prefix=f"forma-qa-hex-{size_gib}-", dir=fixture_parent,
    ) as work:
        fixture = Path(work)
        path = fixture / f"native sparse {size_gib} GiB.bin"
        size = size_gib * GIB
        stat = write_fixture(path, size)
        baseline = Image.from_disk(path)
        old = path.stat()
        report["hex_case"]["phase"] = "prepare_app"
        desktop = HexDesktop(binary, out, fixture, renderer, 1.0, report)
        try:
            with path.open("rb") as source:
                def check(offset, method):
                    expected = os.pread(source.fileno(), 1, offset)
                    require(len(expected) == 1, f"Independent byte missing at {offset}")
                    desktop.copy_byte(offset, expected, method)

                started = time.monotonic()
                desktop.phase("launch_open")
                window = desktop.start(path, f"{size_gib}GiB-open")
                desktop.phase("first_byte")
                check(0, "start")
                stat["ready_copy_observation_ms"] = round((time.monotonic() - started) * 1000, 3)
                desktop.capture(window, f"{size_gib}GiB-start")

                desktop.phase("middle")
                midpoint = size // 2 + 1
                require(midpoint > 2**32, "Fixture must verify a 64-bit offset")
                desktop.jump(str(midpoint))
                check(midpoint, "decimal Ctrl+G")
                desktop.capture(window, f"{size_gib}GiB-middle")

                desktop.phase("hole")
                hole = size // 4 + 17
                desktop.jump(hex(hole))
                check(hole, "hex Ctrl+G into unallocated range")
                desktop.phase("end")
                desktop.keys("ctrl+End")
                check(size - 1, "Ctrl+End")
                desktop.capture(window, f"{size_gib}GiB-end")

                # Input/Save must not turn a viewer into a text editor, make a file
                # dirty, or alter any bytes. The external fixture is synthetic.
                desktop.phase("read_only")
                desktop.set_clipboard("This must not overwrite the sparse fixture")
                desktop.keys("ctrl+v", "ctrl+s")
                desktop.expect_title(window, path)
                check(size - 1, "Ctrl+V / Ctrl+S left the last byte unchanged")
                desktop.close(window)

            desktop.phase("verify_source")
            stat["reference_compare"] = verify_entire_logical_file(path, baseline)
            new = path.stat()
            require((old.st_dev, old.st_ino, old.st_mtime_ns) ==
                    (new.st_dev, new.st_ino, new.st_mtime_ns),
                    "Viewer replaced or rewrote its read-only fixture")
            require(not list(desktop.profile.glob("recovery-v1/*.snapshot")),
                    "Read-only viewer unexpectedly created a recovery snapshot")
            report["fixtures"].append(stat)
            desktop.phase("passed")
            desktop.record(f"read-only native hex viewer {size_gib} GiB: exact source, offsets including above 4 GiB, no writes")
        finally:
            desktop.cleanup()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/forma-ide"))
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--renderer", choices=("cpu", "vulkan"), default="cpu")
    parser.add_argument("--sizes-gib", type=int, nargs="+", default=[10, 100, 101])
    parser.add_argument("--fixture-parent", type=Path)
    args = parser.parse_args()
    require(sys.platform == "linux" and os.environ.get("DISPLAY"),
            "A dedicated Linux X11 display is required")
    require(shutil.which("xdotool") and shutil.which("xclip"), "Install xdotool and xclip")
    require(all(gib >= 10 for gib in args.sizes_gib), "Fixtures must be at least 10 GiB")
    binary = args.binary.resolve(strict=True)
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    with binary.open("rb") as exe:
        digest = hashlib.file_digest(exe, "sha256").hexdigest()
    git = invoke("git", "rev-parse", "HEAD")
    git_status = invoke("git", "status", "--porcelain")
    report = {
        "status": "FAILED",
        "platform": platform.platform(),
        "binary_sha256": digest,
        "git_sha": git.stdout.decode().strip() if git.returncode == 0 else None,
        "git_worktree_clean": not git_status.stdout if git_status.returncode == 0 else None,
        "requested_renderer": args.renderer,
        "scope": "Native read-only viewing; sparse files; timing includes XTest/clipboard and is not a hardware benchmark.",
        "renderers": [],
        "passed": [],
        "screenshots": [],
        "fixtures": [],
        "copied_bytes": [],
    }
    try:
        for gib in args.sizes_gib:
            exercise(binary, out, args.fixture_parent, gib, args.renderer, report)
        report["status"] = "PASSED"
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        report["error"] = str(error)
        print(f"FAIL {error}", file=sys.stderr)
        return 1
    finally:
        (out / "report.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n",
                                        encoding="utf-8")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, subprocess.SubprocessError) as problem:
        print(f"QA failed: {problem}", file=sys.stderr)
        raise SystemExit(1) from problem
