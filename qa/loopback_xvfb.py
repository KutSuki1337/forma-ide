#!/usr/bin/env python3
"""Run native QA on an authenticated Xvfb when the Linux runner has only loopback."""

import argparse
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time


def select_display():
    for _ in range(32):
        display = 101 + secrets.randbelow(400)
        if Path(f"/tmp/.X{display}-lock").exists():
            continue
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
            try:
                listener.bind(("127.0.0.1", 6000 + display))
            except OSError:
                continue
        return display
    raise RuntimeError("Could not find a free loopback display")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--screen", default="1920x1080x24")
    parser.add_argument("--dpi", type=int, default=96)
    parser.add_argument("--disable-mit-shm", action="store_true")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command or not re.fullmatch(r"[1-9]\d{2,4}x[1-9]\d{2,4}x24", args.screen):
        parser.error("Supply --screen WxHx24 and -- COMMAND [ARGUMENTS...]")
    if not 72 <= args.dpi <= 288:
        parser.error("--dpi must be between 72 and 288")
    if sys.platform != "linux":
        parser.error("Use a Linux network namespace or regular xvfb-run")
    interfaces = {
        row.split(":", 1)[0].strip()
        for row in Path("/proc/net/dev").read_text().splitlines() if ":" in row
    }
    # The Xvfb inet transport listens on every interface. Never use it when the
    # runner can expose that listener externally; use Unix socket xvfb-run then.
    if interfaces != {"lo"}:
        parser.error("Unisolated network: use xvfb-run -a instead")
    number = select_display()
    with tempfile.TemporaryDirectory(prefix="forma-qa-display-") as directory:
        authority = Path(directory) / "Xauthority"
        authority.touch(mode=0o600)
        env = dict(os.environ, DISPLAY=f"127.0.0.1:{number}", XAUTHORITY=str(authority))
        subprocess.run(["xauth", "add", env["DISPLAY"], "MIT-MAGIC-COOKIE-1",
                        secrets.token_hex(16)], check=True, timeout=5, env=env)
        extensions = ["-extension", "MIT-SHM"] if args.disable_mit_shm else []
        with tempfile.TemporaryFile() as logs:
            server = subprocess.Popen(
                ["Xvfb", f":{number}", "-screen", "0", args.screen, "-dpi", str(args.dpi),
                 "-nolisten", "local", "-nolisten", "unix", "-nolisten", "inet6",
                 "-listen", "inet", "-auth", str(authority), "-noreset", *extensions],
                stdout=logs, stderr=subprocess.STDOUT, env=env,
            )
            try:
                for _ in range(60):
                    if server.poll() is not None:
                        break
                    if subprocess.run(["xrandr"], check=False, capture_output=True,
                                      timeout=2, env=env).returncode == 0:
                        return subprocess.run(command, env=env, check=False).returncode
                    time.sleep(0.10)
                logs.seek(0)
                raise RuntimeError("Xvfb did not start:\n" + logs.read().decode(errors="replace"))
            finally:
                if server.poll() is None:
                    server.terminate()
                    try:
                        server.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        server.kill()
                        server.wait(timeout=5)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"QA display failed: {error}", file=sys.stderr)
        raise SystemExit(1) from error
