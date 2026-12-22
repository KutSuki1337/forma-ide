#!/usr/bin/python3
"""Private test double for a disposable same-owner installation only."""
import os
from pathlib import Path
import stat
import sys

INPUT = '# dirty fixture 😀e\u0301Ж中\nprint("😀e\u0301Ж中", , 1)'.encode()
ARGS = ("analyze-stdin", "python")

def main():
    directory = Path(__file__).resolve().parent
    mode = directory.stat()
    if mode.st_uid != os.getuid() or stat.S_IMODE(mode.st_mode) != 0o700:
        return 80
    if tuple(sys.argv[1:]) != ARGS:
        genuine = directory / "forma-lang.real"
        info = genuine.lstat()
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
                or info.st_mode & 0o022 or not info.st_mode & 0o111):
            return 81
        os.execv(genuine, [str(genuine), *sys.argv[1:]])
    # One extra byte detects excess input. Exact input is accepted only at EOF.
    if sys.stdin.buffer.read(len(INPUT) + 1) != INPUT:
        return 82
    # Pair pid with birth time so checking reaping cannot mistake PID reuse.
    tail = Path("/proc/self/stat").read_text().rsplit(")", 1)[1].split()
    receipt = directory / "failure-receipt"
    fd = os.open(receipt, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w", encoding="ascii") as output:
        output.write(f"ACCEPTED_DIRTY_INPUT {os.getpid()} {tail[19]}\n")
    return 83

if __name__ == "__main__":
    raise SystemExit(main())
