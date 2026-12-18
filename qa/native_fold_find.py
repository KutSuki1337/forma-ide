#!/usr/bin/env python3
"""Check nested-fold reveal on a real X11 window without OCR or persisted captures."""
import argparse
from pathlib import Path
import tempfile
from native_x11 import Desktop, invoke, wait_until

def mask(d, window, row):
    # Fixed 1180x740 physical window, scale=1, sidebar open. Target only
    # neighboring source glyphs, never the active selection or caret.
    width, height, x, y = 282, 20, 358, 109 + row * 23
    raw = invoke(*d.import_cmd, "-window", window, "-crop",
                 f"{width}x{height}+{x}+{y}", "-depth", "8", "rgb:-",
                 timeout=15, check=True).stdout
    if len(raw) != width * height * 3:
        raise RuntimeError("Unexpected crop dimensions")
    return {i // 3 for i in range(0, len(raw), 3) if max(raw[i:i + 3]) > 104}

def agreed(left, right):
    return len(left & right) / max(1, len(left | right))

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="forma-fold-find-") as temp:
        root = Path(temp)
        for directory in ("runtime", "out", "editor"):
            (root / directory).mkdir(mode=0o700)
        p = root / "editor" / "sample.py"
        source = (b"class Grove:\n    def internal(self):\n"
                  b"        fruit = 'cranberry'\n        return 'nested_leaf'\n"
                  b"    def sibling(self):\n        return 'outer_leaf'\n"
                  b"outside = 'end'\n")
        p.write_bytes(source)
        d = Desktop(args.binary.resolve(strict=True), root / "out", root / "runtime",
                    "cpu", 1.0, {"passed": [], "renderers": []}, (1180, 740))
        try:
            w = d.start(p, "fold-find")
            d.keys("ctrl+Home")
            def baseline():
                sample = (mask(d, w, 3), mask(d, w, 5))
                return sample if min(map(len, sample)) > 150 else None
            before = wait_until("both neighbors initially painted", baseline)
            d.keys("Down", "ctrl+shift+bracketleft")
            wait_until("inner folded", lambda: agreed(mask(d, w, 3), before[0]) < 0.6)
            d.keys("ctrl+Home", "ctrl+shift+bracketleft")
            wait_until("both source rows hidden", lambda: all(
                agreed(mask(d, w, row), expected) < 0.5
                for row, expected in zip((3, 5), before)))
            d.keys("ctrl+f")
            d.set_clipboard("cranberry")
            d.keys("ctrl+v", "Return")
            # No arrow, copy or editor pointer action can independently reveal
            # the rows between Submit and this assertion.
            wait_until("both hidden neighbors reappear on Submit", lambda: all(
                agreed(mask(d, w, row), expected) > 0.82
                for row, expected in zip((3, 5), before)))
            d.set_clipboard("unrelated-sentinel")
            d.keys("ctrl+c")
            wait_until("real selected text replaces the clipboard sentinel",
                       lambda: invoke("xclip", "-selection", "clipboard", "-out",
                                      "-target", "UTF8_STRING", timeout=2).stdout == b"cranberry")
            d.expect_title(w, p)
            if p.read_bytes() != source:
                raise RuntimeError("Navigation modified the source file")
            d.close(w)
        finally:
            if d.app and d.app.poll() is None:
                d.app.kill()
                d.app.wait()
            d.stop_clipboard()
    print("PASS nested fold/find: both original neighboring glyph rows, fresh clipboard, unchanged file")

if __name__ == "__main__":
    main()
