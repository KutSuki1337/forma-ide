#!/usr/bin/env python3
"""Synthetic Linux/X11 analyzer-failure and recovery acceptance for Forma 5540627."""
import argparse
import ast
import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time

FIXTURE_SHA = "49a85e4434b9d84c0f44937e8fb76e5fe553de8dcaa6b8aeb9607876cf6d407d"
QA_PINS = {
    "native_x11.py": "af227528782f698398d8813903426eef65c0eca82e30857748051b986270fe3c",
    "native_diagnostic_jump.py": "f3df7d2be45d0a22163456cf63610ff681065ebb13bb1b9bd023bd22c00acd05",
}
EXPR = 'print("😀e\u0301Ж中", , 1)'
CLEAN = ("# initial\n" + EXPR).encode()
DIRTY = ("# dirty fixture 😀e\u0301Ж中\n" + EXPR).encode()
RECEIPT = re.compile(rb"ACCEPTED_DIRTY_INPUT ([1-9][0-9]{0,9}) ([0-9]{1,20})\n")
UNAVAILABLE = "Language worker unavailable or result exceeds limits."
SECOND_BEFORE = "before café Ж猫"
SECOND_AFTER = "after ё雪🙂"
SECOND_TAIL = b"\r\nkept\rfinal\nno-newline"
SECOND_RAW = b"\xef\xbb\xbf" + SECOND_BEFORE.encode() + SECOND_TAIL
SECOND_SAVED = b"\xef\xbb\xbf" + SECOND_AFTER.encode() + SECOND_TAIL


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def digest(path):
    with path.open("rb") as p:
        return hashlib.file_digest(p, "sha256").hexdigest()


def pinned(path, sha):
    require(not path.is_symlink() and path.is_file(), f"{path.name}: need regular nonsymlink input")
    require(digest(path) == sha, f"{path.name}: digest mismatch")
    return path.resolve(strict=True)


def punctuation(raw):
    start = raw.rindex(b", ,") + 2
    require(start - (raw.index(b"\n") + 1) == 22, "wrong fixture punctuation")
    return start


def receipt_value(raw):
    match = RECEIPT.fullmatch(raw)
    return (int(match[1]), int(match[2])) if match else None


def proc_birth(raw):
    # The comm field can contain spaces and closing parentheses.
    fields = raw.rsplit(b")", 1)[-1].split()
    if len(fields) <= 19 or not fields[19].isdigit():
        raise ValueError("unrecognized proc stat record")
    return int(fields[19])


def normal_bytes(physical):
    return physical.decode("utf-8-sig").replace("\r\n", "\n").replace("\r", "\n").encode()


def unavailable_words(raw):
    words = re.findall(r"[a-z]+", raw.decode("utf-8", "replace").lower())
    return words == re.findall(r"[a-z]+", UNAVAILABLE.lower())


def status_crop(width, height):
    # view_symbols::show's popup and first message line, at Desktop scale 1.
    require(width >= 560 and height >= 260, "fixture window is too small to read the full label")
    w = min(656, max(128, width - 20))
    h = min(378, max(120, height - 20))
    x = (width - w) / 2
    y = max(5, (height - h) * 0.27)
    return f"{w - 20}x38+{round(x + 10)}+{round(y + 79)}"


def self_check(fixture):
    tree = ast.parse(fixture.read_text(encoding="utf-8"))
    values = {target.id: row.value for row in tree.body if isinstance(row, ast.Assign)
              for target in row.targets if isinstance(target, ast.Name)}
    inp = values["INPUT"]
    require(isinstance(inp, ast.Call) and isinstance(inp.func, ast.Attribute)
            and inp.func.attr == "encode" and not inp.args and not inp.keywords
            and ast.literal_eval(inp.func.value).encode() == DIRTY, "fixture INPUT differs")
    require(ast.literal_eval(values["ARGS"]) == ("analyze-stdin", "python"), "fixture ARGS differ")
    require(punctuation(DIRTY) > punctuation(CLEAN), "disk and buffer offsets must differ")
    require(receipt_value(b"ACCEPTED_DIRTY_INPUT 42 17\n") == (42, 17), "receipt parser")
    for bad in (b"", b"ACCEPTED_DIRTY_INPUT 42 17", b"ACCEPTED_DIRTY_INPUT 0 17\n",
                b"ACCEPTED_DIRTY_INPUT 42 17\nPATH\n"):
        require(receipt_value(bad) is None, "invalid receipt accepted")
    raw = b"42 (synthetic ) process) S " + b"0 " * 18 + b"17 0"
    require(proc_birth(raw) == 17, "process identity parser")
    for head, raw in [(SECOND_BEFORE, SECOND_RAW), (SECOND_AFTER, SECOND_SAVED)]:
        require(normal_bytes(raw) == (head + "\nkept\nfinal\nno-newline").encode(),
                "second-tab normalization oracle")
        require(raw.endswith(SECOND_TAIL) and raw.startswith(b"\xef\xbb\xbf"),
                "second-tab physical-byte oracle")
    require(status_crop(1180, 740) == "636x38+272+177", "status crop geometry")
    require(unavailable_words(b"Language worker unavailable or\nresult exceeds limits."), "OCR full label")
    for different in (b"Analyzing declarations", b"No declarations in this buffer",
                      b"worker unavailable", b"Language worker unavailable or result exceeds"):
        require(not unavailable_words(different), "ambiguous OCR accepted")
    print("PASS fixture/offset/receipt, second-tab physical bytes, and exact OCR-label self-check",
          flush=True)


def local_display():
    interfaces = {row.split(":", 1)[0].strip()
                  for row in Path("/proc/net/dev").read_text().splitlines() if ":" in row}
    auth = Path(os.environ.get("XAUTHORITY", ""))
    require(interfaces == {"lo"} and re.fullmatch(r"127\.0\.0\.1:[0-9]+", os.environ.get("DISPLAY", ""))
            and auth.is_file() and auth.stat().st_uid == os.getuid()
            and stat.S_IMODE(auth.stat().st_mode) == 0o600,
            "Use the authenticated loopback-only qa/loopback_xvfb.py runner")


def install_worker(install, source):
    transient = install / ".replacement"
    with source.open("rb") as inp, transient.open("xb") as out:
        shutil.copyfileobj(inp, out)
    transient.chmod(0o700)
    transient.replace(install / "forma-lang")


def observe_failure(install, wait_until):
    path = install / "failure-receipt"

    def read():
        try:
            meta = path.lstat()
        except FileNotFoundError:
            return None
        require(stat.S_ISREG(meta.st_mode) and meta.st_uid == os.getuid()
                and stat.S_IMODE(meta.st_mode) == 0o600 and meta.st_nlink == 1, "bad receipt identity")
        with path.open("rb") as handle:
            return receipt_value(handle.read(100))

    pid, birth = wait_until("test double accepted exactly the dirty buffer", read, timeout=8)

    def reaped():
        try:
            return proc_birth(Path(f"/proc/{pid}/stat").read_bytes()) != birth
        except FileNotFoundError:
            return True

    wait_until("analyzer child reaped (not merely a zombie)", reaped, timeout=8)


def popup_png(d, window, invoke):
    result = invoke("xdotool", "getwindowgeometry", "--shell", window, check=True)
    geometry = dict(line.split("=", 1) for line in result.stdout.decode("ascii").splitlines()
                    if "=" in line)
    crop = status_crop(int(geometry["WIDTH"]), int(geometry["HEIGHT"]))
    frame = invoke(*d.import_cmd, "-window", window, "-crop", crop, "+repage", "png:-",
                   timeout=6, check=True).stdout
    require(frame.startswith(b"\x89PNG\r\n\x1a\n") and len(frame) < 1024 * 1024,
            "could not capture the bounded synthetic popup crop")
    return frame


def inspect_unavailable(d, window, mode, capture, invoke, wait_until):
    if mode == "unchecked":
        print("PENDING rendered Unavailable: behavioral checks only", flush=True)
        return
    if mode == "capture":
        frame = popup_png(d, window, invoke)
        require(capture and capture.is_absolute(), "an absolute private capture destination is required")
        folder = capture.parent.lstat()
        require(stat.S_ISDIR(folder.st_mode) and folder.st_uid == os.getuid()
                and stat.S_IMODE(folder.st_mode) == 0o700, "capture parent must be an owned 0700 directory")
        with capture.open("xb") as target:
            target.write(frame)
        print("PENDING rendered Unavailable: manually read the private crop for: " + UNAVAILABLE,
              flush=True)
        return

    def displayed():
        try:
            frame = popup_png(d, window, invoke)
            for segmentation in ("7", "6"):
                text = invoke("tesseract", "stdin", "stdout", "-l", "eng", "--psm", segmentation,
                              input=frame, timeout=5, check=True).stdout
                if unavailable_words(text):
                    return True
            return False
        except subprocess.SubprocessError:
            return False

    wait_until("exact rendered Unavailable label from popup OCR", displayed, timeout=15)
    d.record("rendered Unavailable label explicitly verified by OCR")


def suite(root, source_app, source_worker, fixture, qa, mode, capture):
    sys.path.insert(0, str(qa))
    from native_x11 import Desktop, invoke, wait_until
    from native_diagnostic_jump import on_disk, real_worker

    install, work = root / "install", root / "runtime"
    install.mkdir(mode=0o700)
    work.mkdir(mode=0o700)
    app = install / "forma-ide"
    genuine = install / "forma-lang.real"
    for source, dest in ((source_app, app), (source_worker, genuine)):
        shutil.copyfile(source, dest)
        dest.chmod(0o700)
    install_worker(install, genuine)
    path = work / "analyzer-loss.py"
    exact = on_disk(CLEAN.decode(), "utf16be")
    path.write_bytes(exact)
    print("FORMA_LOSS_PHASE GENUINE_ANALYZER", flush=True)
    ends = {raw: real_worker(genuine, "python", raw, punctuation(raw), "PY-SYNTAX")
            for raw in (CLEAN, DIRTY)}
    d = Desktop(app, work, work, "cpu", 1.0, {"passed": [], "renderers": []}, (1180, 740))
    d.env["HOME"] = str(work)
    d.env["FORMA_LANG"] = "en"

    def copy_is(expected, *, all_text=False, reseed=True):
        if reseed:
            d.set_clipboard("unrelated clipboard sentinel")
        if all_text:
            d.keys("ctrl+a")
        d.keys("ctrl+c")
        wait_until("exact fresh editor clipboard",
                   lambda: invoke("xclip", "-selection", "clipboard", "-out", "-target",
                                  "UTF8_STRING", timeout=2).stdout == expected, timeout=6)

    def overlay():
        d.keys("ctrl+shift+o")

    def jump_and_splice(window, raw, marker, *, first):
        d.keys("ctrl+Home")
        overlay()
        time.sleep(4.5)
        d.keys("Return")
        phase = "HEALTHY" if first else "RECOVERY"
        print(f"FORMA_LOSS_PHASE {phase}_PASTE", flush=True)
        d.set_clipboard(marker)
        d.keys("ctrl+v")
        if first:
            d.expect_title(window, path, dirty=True)
        at = punctuation(raw)
        print(f"FORMA_LOSS_PHASE {phase}_BYTES", flush=True)
        # Keep the paste owner alive until Forma processes Ctrl+V. The marker
        # and the full expected buffer differ, so stale clipboard cannot pass.
        copy_is(raw[:at] + marker.encode() + raw[ends[raw]:], all_text=True, reseed=False)
        require(path.read_bytes() == exact, "navigation unexpectedly wrote the file")
        print(f"FORMA_LOSS_PHASE {phase}_UNDO", flush=True)
        d.keys("ctrl+z")
        copy_is(raw, all_text=True, reseed=False)

    def exercise_second_tab(window):
        second = work / "separate-editor.txt"
        second.write_bytes(SECOND_RAW)
        d.open_from_ui(window, second)
        d.set_clipboard(SECOND_AFTER)
        d.keys("ctrl+Home", "shift+End", "ctrl+v")
        d.expect_title(window, second, dirty=True)
        copy_is(normal_bytes(SECOND_SAVED), all_text=True)
        require(second.read_bytes() == SECOND_RAW, "second tab wrote before Save")

        d.keys("ctrl+z")
        d.expect_title(window, second)
        copy_is(normal_bytes(SECOND_RAW), all_text=True)
        d.keys("ctrl+shift+z")
        d.expect_title(window, second, dirty=True)
        copy_is(normal_bytes(SECOND_SAVED), all_text=True)
        require(second.read_bytes() == SECOND_RAW, "second tab Undo/Redo wrote before Save")

        d.keys("ctrl+s")
        wait_until("explicit Save writes exact second-tab bytes",
                   lambda: second.read_bytes() == SECOND_SAVED, timeout=10)
        d.expect_title(window, second)
        d.keys("ctrl+w")
        d.expect_title(window, path, dirty=True)
        d.open_from_ui(window, second)
        copy_is(normal_bytes(SECOND_SAVED), all_text=True)
        require(second.read_bytes() == SECOND_SAVED, "reopen changed second-tab physical bytes")
        d.keys("ctrl+w")
        d.expect_title(window, path, dirty=True)
        copy_is(DIRTY, all_text=True)
        require(path.read_bytes() == exact, "secondary save or reopen changed first tab")
        d.record("second tab edit, Undo/Redo, explicit Save and actual close/reopen preserve physical bytes")

    try:
        print("FORMA_LOSS_PHASE OPEN_WINDOW", flush=True)
        window = d.start(path, "analyzer-loss")
        print("FORMA_LOSS_PHASE HEALTHY_JUMP", flush=True)
        jump_and_splice(window, CLEAN, "FORMA_JUMP_BEFORE_LOSS", first=True)
        d.expect_title(window, path)
        d.record("genuine analyzer jump before loss")
        d.set_clipboard(DIRTY.decode())
        d.keys("ctrl+a", "ctrl+v")
        d.expect_title(window, path, dirty=True)
        copy_is(DIRTY, all_text=True)

        print("FORMA_LOSS_PHASE INJECT_FAILURE", flush=True)
        install_worker(install, fixture)
        d.keys("ctrl+Home", "shift+End")
        overlay()
        print("FORMA_LOSS_PHASE WAIT_REAP", flush=True)
        observe_failure(install, wait_until)
        time.sleep(4.5)
        print("FORMA_LOSS_PHASE OBSERVE_UNAVAILABLE", flush=True)
        inspect_unavailable(d, window, mode, capture, invoke, wait_until)
        print("FORMA_LOSS_PHASE CHECK_FAILED_JUMP", flush=True)
        d.keys("Return", "Escape")
        copy_is(DIRTY.split(b"\n", 1)[0])
        copy_is(DIRTY, all_text=True)
        d.expect_title(window, path, dirty=True)
        require(path.read_bytes() == exact, "analyzer failure wrote original bytes")
        d.record("failed analyzer accepted dirty snapshot, was reaped and did not move or edit editor")
        print("FORMA_LOSS_PHASE SECOND_TAB", flush=True)
        exercise_second_tab(window)

        install_worker(install, genuine)
        require(digest(install / "forma-lang") == digest(genuine), "restored sibling differs")
        print("FORMA_LOSS_PHASE RECOVERY_JUMP", flush=True)
        jump_and_splice(window, DIRTY, "FORMA_JUMP_AFTER_LOSS", first=False)
        d.expect_title(window, path, dirty=True)
        d.record("reopening picker after restoring real sibling jumps to the still-dirty byte offset")
        d.keys("ctrl+z")
        d.expect_title(window, path)
        copy_is(CLEAN, all_text=True)
        require(path.read_bytes() == exact, "undo failed physical UTF-16BE/CRLF oracle")
        d.close(window)
    finally:
        d.cleanup()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--self-check", action="store_true")
    parser.add_argument("--qa", type=Path)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--app-sha256")
    parser.add_argument("--worker-sha256")
    parser.add_argument("--unavailable", choices=("ocr", "capture", "unchecked"), default="ocr")
    parser.add_argument("--capture", type=Path)
    a = parser.parse_args()
    fixture = pinned(a.fixture, FIXTURE_SHA)
    self_check(fixture)
    if a.self_check:
        return
    require(a.qa and a.binary and a.app_sha256 and a.worker_sha256,
            "supply exact QA directory, absolute app and both binary pins")
    require(a.binary.is_absolute() and a.binary.name == "forma-ide", "select an absolute Forma app")
    qa = a.qa.resolve(strict=True)
    for name, sha in QA_PINS.items():
        pinned(qa / name, sha)
    app = pinned(a.binary, a.app_sha256)
    worker = pinned(a.binary.with_name("forma-lang"), a.worker_sha256)
    print("FORMA_LOSS_PHASE INPUT_PREFLIGHT", flush=True)
    local_display()
    if a.unavailable != "unchecked":
        require(shutil.which("magick") or shutil.which("import"), "ImageMagick capture tool required")
    if a.unavailable == "ocr":
        require(shutil.which("tesseract"),
                "Use local Tesseract English, or explicitly select capture/unchecked")
    if a.unavailable == "capture":
        require(a.capture, "supply --capture in an owned 0700 directory")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="forma-analyzer-loss-") as tmp:
        suite(Path(tmp), app, worker, fixture, qa, a.unavailable, a.capture)


if __name__ == "__main__":
    main()
