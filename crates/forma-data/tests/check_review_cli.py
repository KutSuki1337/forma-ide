#!/usr/bin/env python3
"""Exercise the user's review/confirm/undo entry point with only nonsensitive temp text."""

import argparse
import hashlib
import os
import subprocess
import tempfile
from pathlib import Path


def verify(binary):
    binary = binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="forma-reviewed-cli-") as temp:
        base = Path(temp).resolve()
        root, state = base / "workspace", base / "private-state"
        root.mkdir()
        state.mkdir(mode=0o700)
        os.chmod(state, 0o700)
        source = root / "note.txt"
        original = b"\xef\xbb\xbfold\r\nlast"
        final = "\ufeffновый\r\nlast".encode()
        source.write_bytes(original)

        def start(mode, accept, callback=None, expected=True):
            args = [str(binary), mode, str(root), "note.txt", str(state)]
            if mode == "apply":
                args += ["3", "6", "новый"]
            proc = subprocess.Popen(args, encoding="utf-8", stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            before, after = (original, final) if mode == "apply" else (final, original)
            parts = []
            while True:
                line = proc.stdout.readline()
                if not line:
                    raise AssertionError((proc.poll(), proc.stderr.read()))
                parts.append(line)
                if line.startswith("To confirm, type: "):
                    break
            view = "".join(parts)
            assert hashlib.sha256(before).hexdigest() in view and hashlib.sha256(after).hexdigest() in view
            assert source.read_bytes() == before
            if callback:
                callback()
            reply = line.split(": ", 1)[1].strip() if accept else "reject"
            remaining, stderr = proc.communicate(reply + "\n", timeout=6)
            assert (proc.returncode == 0) == expected, (proc.returncode, stderr)
            return remaining

        preview = subprocess.run([str(binary), "preview", str(root), "note.txt", "3", "6", "новый"], capture_output=True, encoding="utf-8", timeout=5, check=True)
        assert '"новый"' in preview.stdout and source.read_bytes() == original
        start("apply", False, expected=False)
        assert not list(state.iterdir())
        assert "applied" in start("apply", True) and source.read_bytes() == final
        assert "rolled back" in start("rollback", True) and source.read_bytes() == original
        assert "applied" in start("apply", True)
        manual = final + b" manual"
        start("rollback", True, lambda: source.write_bytes(manual), expected=False)
        assert source.read_bytes() == manual
        denied = subprocess.run([str(binary), "rollback", str(root), "note.txt", str(state)], capture_output=True, timeout=5)
        assert denied.returncode != 0 and source.read_bytes() == manual
        assert sorted(p.name for p in root.iterdir()) == ["note.txt"]
        print("PASS: real CLI preview + one-use approval, exact bytes and SHA-256, fresh-process rollback, refusal after manual edit, no workspace checkpoints")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    verify(parser.parse_args().binary)
