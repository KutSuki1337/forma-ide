#!/usr/bin/env python3
"""Synthetic acceptance fixture for the actual Forma X11 diagnostic jump."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time

CASES = (
    ("python", "py", "# fixture\n" + 'print("😀e\u0301Ж中", , 1)', ",", 22, "PY-SYNTAX"),
    ("rust", "rs", "// fixture\n" + 'fn main() { let _ = "😀e\u0301Ж中"; let x = ; }',
     ";", 44, "RS-SYNTAX"),
)
MARK = "FORMA_DIAGNOSTIC_QA"


def expected_source(lang, source, punctuation, prefix_size):
    raw = source.encode("utf-8")
    first = raw.index(b"\n") + 1
    punct = raw.rindex(punctuation.encode("ascii"))
    if punct - first != prefix_size:
        raise RuntimeError(f"{lang}: independent byte oracle differs")
    before = raw[first:punct].decode("utf-8")
    if len(before.encode("utf-16-le")) // 2 == prefix_size or len(before) == prefix_size:
        raise RuntimeError("fixture does not distinguish UTF-8 from other units")
    return raw, punct


def on_disk(source, encoding):
    if encoding == "utf8":
        return source.encode("utf-8")
    return b"\xfe\xff" + source.replace("\n", "\r\n").encode("utf-16be")


def real_worker(worker, lang, raw, start, code):
    result = subprocess.run(
        [str(worker), "analyze-stdin", lang], input=raw,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=6, check=True,
    )
    if len(result.stdout) > 65536:
        raise RuntimeError(f"{lang}: worker response exceeded fixture budget")
    frame = json.loads(result.stdout)
    diagnostics = frame.get("diagnostics")
    if frame.get("language") != lang or frame.get("symbols") != [] or not diagnostics:
        raise RuntimeError(f"{lang}: real worker did not report syntax failure")
    head = diagnostics[0]
    span = head["range"]
    end = span["end"]["byte"]
    if (head.get("code") != code or head.get("severity") != "error"
            or span["start"]["byte"] != start or end not in (start, start + 1)):
        raise RuntimeError(f"{lang}: real worker did not target the expected punctuation")
    return end


def native(root, binary, case, encoding, end):
    from native_x11 import Desktop, invoke, wait_until
    lang, suffix, source, punctuation, prefix_size, _ = case
    raw, start = expected_source(lang, source, punctuation, prefix_size)
    work = root / f"{lang}-{encoding}"
    work.mkdir(mode=0o700)
    path = work / f"inert.{suffix}"
    exact = on_disk(source, encoding)
    path.write_bytes(exact)
    report = {"passed": [], "renderers": []}
    d = Desktop(binary, work, work, "cpu", 1.0, report)
    d.env["HOME"] = str(work)
    try:
        window = d.start(path, "diagnostic")
        d.keys("ctrl+Home", "ctrl+shift+o")
        # Analysis is asynchronous; use a single deliberate Return after the
        # reviewed worker budget, never an Enter loop that could edit the file.
        time.sleep(4.5)
        d.keys("Return")
        d.set_clipboard(MARK)
        d.keys("ctrl+v")
        d.expect_title(window, path, dirty=True)
        if path.read_bytes() != exact:
            raise RuntimeError("disk changed before explicit Save")
        d.keys("ctrl+a", "ctrl+c")
        mutated = raw[:start] + MARK.encode("ascii") + raw[end:]

        def copied():
            x = invoke("xclip", "-selection", "clipboard", "-out", "-target", "UTF8_STRING", timeout=2)
            return x.returncode == 0 and x.stdout == mutated

        wait_until(f"{lang}/{encoding}: exact in-window splice", copied, timeout=5)
        d.keys("ctrl+z")
        d.expect_title(window, path)
        if path.read_bytes() != exact:
            raise RuntimeError("source bytes changed after Undo")
        d.close(window)
    finally:
        d.cleanup()



def self_check():
    for lang, _, source, punctuation, count, _ in CASES:
        raw, at = expected_source(lang, source, punctuation, count)
        if raw[at:at+1] != punctuation.encode("ascii"):
            raise RuntimeError("punctuation oracle mismatch")
        if on_disk(source, "utf8").decode() != source:
            raise RuntimeError("UTF-8 fixture mismatch")
        if on_disk(source, "utf16be").decode("utf-16").replace("\r\n", "\n") != source:
            raise RuntimeError("UTF-16BE/CRLF fixture mismatch")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-check", action="store_true")
    parser.add_argument("--binary", type=Path)
    args = parser.parse_args()
    self_check()
    if args.self_check:
        return
    if args.binary is None or not args.binary.is_absolute():
        parser.error("select an absolute release binary")
    worker = args.binary.with_name("forma-lang")
    if any(path.is_symlink() or not path.is_file() for path in (args.binary, worker)):
        raise RuntimeError("release app and its sibling analyzer are required")
    with tempfile.TemporaryDirectory(prefix="forma-diagnostic-") as directory:
        root = Path(directory)
        for case in CASES:
            lang, _, source, punctuation, count, code = case
            raw, start = expected_source(lang, source, punctuation, count)
            end = real_worker(worker, lang, raw, start, code)
            for encoding in ("utf8", "utf16be"):
                native(root, args.binary, case, encoding, end)


if __name__ == "__main__":
    main()
