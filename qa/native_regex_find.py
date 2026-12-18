#!/usr/bin/env python3
"""Read-only native regex gate using a real X11 field, selection and clipboard."""
import argparse
from pathlib import Path
import tempfile
from native_x11 import Desktop, invoke, wait_until


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="forma-regex-") as temp:
        root = Path(temp)
        for group in ("out", "profile", "project"):
            (root / group).mkdir(mode=0o700)
        p = root / "project" / "sample.txt"
        raw = b"\xfe\xff" + "α1\r\nββ2\r👩‍💻\n[αβ]+".encode("utf-16be")
        p.write_bytes(raw)
        d = Desktop(args.binary.resolve(strict=True), root / "out", root / "profile",
                    "cpu", 1.0, {"passed": [], "renderers": []}, (1180, 740))
        try:
            w = d.start(p, "regex")
            def paste(v):
                d.set_clipboard(v)
                d.keys("ctrl+v")
            def copied(expected):
                d.set_clipboard("independent-selection-sentinel")
                def match():
                    d.keys("ctrl+c")
                    r = invoke("xclip", "-selection", "clipboard", "-out", "-target", "UTF8_STRING",
                               timeout=2).stdout
                    return r == expected.encode()
                wait_until("exact fresh X11 selected text", match)
            def stable_pixel():
                return invoke(*d.import_cmd, "-window", w, "-crop", "1x1+112+44",
                              "-depth", "8", "rgb:-", timeout=12, check=True).stdout
            d.keys("ctrl+Home", "ctrl+f")
            paste("[αβ]+")
            d.keys("Return")
            copied("[αβ]+")
            d.keys("ctrl+Home", "ctrl+f", "alt+r")
            paste("(?m)^β+|👩‍💻")
            d.keys("Return")
            copied("ββ")
            d.keys("F3")
            copied("👩‍💻")
            d.keys("shift+F3")
            copied("ββ")
            d.keys("ctrl+Home")
            plain = stable_pixel()
            d.keys("ctrl+f", "alt+r")
            paste("(?m)^")
            wait_until("actual modal is visible", lambda: stable_pixel() != plain)
            d.keys("Return")
            wait_until("zero-width result has closed the modal", lambda: stable_pixel() == plain)
            d.keys("F3", "F3", "shift+Right")
            copied("👩")
            d.expect_title(w, p)
            if p.read_bytes() != raw:
                raise RuntimeError("Find changed a byte of the UTF-16BE source")
            d.close(w)
        finally:
            d.cleanup()
    print("PASS native literal default, regex next/previous, zero-width navigation and unchanged bytes")


if __name__ == "__main__":
    main()
