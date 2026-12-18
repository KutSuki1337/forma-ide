#!/usr/bin/env python3
"""Exercise actual native multi-cursor and column edits without OCR or retained evidence."""
import argparse
from pathlib import Path
import tempfile
from native_x11 import Desktop, invoke, wait_until


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--renderer", choices=("cpu", "vulkan", "fallback"), default="cpu")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="forma-column-") as name:
        base = Path(name)
        for group in ("out", "profile", "project"):
            (base / group).mkdir(mode=0o700)
        p = base / "project" / "columns.txt"
        rows = ["ab\t界z", "中e\u0301r", "x", "", "abcdefgh"]
        eol = ["\r\n", "\r", "\n", "\r\n", ""]
        def wire(lines):
            return b"\xfe\xff" + "".join(a + b for a, b in zip(lines, eol)).encode("utf-16be")
        original = wire(rows)
        p.write_bytes(original)
        d = Desktop(args.binary.resolve(strict=True), base / "out", base / "profile",
                    args.renderer, 1.0, {"passed": [], "renderers": []}, (1180, 740))
        try:
            w = d.start(p, "native-selection")
            def paste(value):
                d.set_clipboard(value)
                d.keys("ctrl+v")
            def save(expected):
                d.keys("ctrl+s")
                d.expect_title(w, p)
                wait_until("exact saved UTF-16BE bytes", lambda: p.read_bytes() == expected)
            def copied(expected):
                d.set_clipboard("unrelated-clipboard-sentinel")
                d.keys("ctrl+c")
                wait_until("real selected text replaces the sentinel", lambda: invoke(
                    "xclip", "-selection", "clipboard", "-out", "-target", "UTF8_STRING",
                    timeout=2).stdout == expected.encode("utf-8"))
            def drag(r1, c1, r2, c2):
                def point(r, c):
                    return (str(round(358 + c * 9.04)), str(118 + r * 23))
                invoke("xdotool", "keydown", "Alt_L", "keydown", "Shift_L",
                       "mousemove", "--window", w, *point(r1, c1), "mousedown", "1",
                       "sleep", ".08", "mousemove", "--window", w, *point(r2, c2),
                       "sleep", ".10", "mouseup", "1", "keyup", "Shift_L", "keyup", "Alt_L",
                       check=True)

            d.keys("ctrl+Home", "ctrl+alt+Down")
            paste("λ")
            d.expect_title(w, p, True)
            if p.read_bytes() != original:
                raise RuntimeError("The multi-cursor edit wrote before explicit Save")
            save(wire(["λ" + rows[0], "λ" + rows[1], *rows[2:]]))
            d.keys("ctrl+z")
            d.expect_title(w, p, True)
            save(original)
            d.keys("Escape", "ctrl+Home")
            drag(4, 5, 0, 2)
            chosen = "\t界\ne\u0301r\n\n\ncde"
            copied(chosen)
            paste("Q")
            d.expect_title(w, p, True)
            save(wire(["abQz", "中Q", "xQ", "Q", "abQfgh"]))
            d.keys("ctrl+z")
            d.expect_title(w, p, True)
            save(original)
            copied(chosen)
            d.keys("F8")
            paste("α\r\nβ\nγ\rδ\nε")
            d.expect_title(w, p, True)
            padded = wire(["abαz", "中β", "x γ", "  δ", "abεfgh"])
            save(padded)
            d.keys("ctrl+z")
            d.expect_title(w, p, True)
            save(original)
            d.keys("ctrl+shift+z")
            d.expect_title(w, p, True)
            save(padded)
            d.close(w)
        finally:
            d.cleanup()
    print("PASS native carets and reverse rectangular drag; explicit padding, clipboard and byte-exact history")


if __name__ == "__main__":
    main()
