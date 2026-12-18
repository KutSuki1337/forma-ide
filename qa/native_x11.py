#!/usr/bin/env python3
"""Drive the release executable through real X11 keyboard, clipboard and close events."""

import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

UTF8_BOM = b"\xef\xbb\xbf"
ORIGINAL = "// Carbon QA: исходник\r\nfn main() { println!(\"hello\"); }"
EDIT = "// Carbon QA: Привет · 中文 · café\nfn main() { println!(\"saved\"); }"
UNSAVED = "// Crash QA: несохранённый · 恢复\nfn main() { println!(\"recovered\"); }"
CLEAN_TITLE_END = " · Forma IDE"
TIMEOUT_SECONDS = 30


def wire_bytes(text):
    return UTF8_BOM + text.replace("\r\n", "\n").replace("\n", "\r\n").encode()


def invoke(*argv, timeout=5, **kwargs):
    return subprocess.run(argv, capture_output=True, timeout=timeout, **kwargs)


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def wait_until(description, predicate, timeout=TIMEOUT_SECONDS):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.08)
    raise RuntimeError(f"Timed out: {description}")


class ClientMessage(ctypes.Structure):
    """Xlib's XClientMessageEvent. Native formats are used even under LP64."""

    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", ctypes.c_void_p),
        ("window", ctypes.c_ulong),
        ("message_type", ctypes.c_ulong),
        ("format", ctypes.c_int),
        ("data", ctypes.c_long * 5),
    ]


class XEvent(ctypes.Union):
    _fields_ = [("client", ClientMessage), ("padding", ctypes.c_long * 24)]


def close_window(window):
    """Ask the app to close as a window manager would; never destroy the window."""
    xlib = ctypes.CDLL("libX11.so.6")
    xlib.XOpenDisplay.argtypes = [ctypes.c_char_p]
    xlib.XOpenDisplay.restype = ctypes.c_void_p
    xlib.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
    xlib.XInternAtom.restype = ctypes.c_ulong
    xlib.XSendEvent.argtypes = [
        ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_long,
        ctypes.POINTER(XEvent),
    ]
    xlib.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
    xlib.XCloseDisplay.argtypes = [ctypes.c_void_p]
    display = xlib.XOpenDisplay(None)
    require(display is not None, "XOpenDisplay failed")
    try:
        protocols = xlib.XInternAtom(display, b"WM_PROTOCOLS", 0)
        delete = xlib.XInternAtom(display, b"WM_DELETE_WINDOW", 0)
        event = XEvent()
        event.client.type = 33  # ClientMessage
        event.client.display = display
        event.client.window = int(window)
        event.client.message_type = protocols
        event.client.format = 32
        event.client.data[0] = delete
        require(
            xlib.XSendEvent(display, int(window), 0, 0, ctypes.byref(event)),
            "Could not deliver WM_DELETE_WINDOW",
        )
        xlib.XSync(display, 0)
    finally:
        xlib.XCloseDisplay(display)


def matches_snapshot(profile, saved_bytes, dirty_bytes):
    expected = (
        b"FORMAJ01"
        + hashlib.sha256(saved_bytes).digest()
        + hashlib.sha256(dirty_bytes).digest()
        + len(dirty_bytes).to_bytes(8, "little")
        + dirty_bytes
    )
    for journal in (profile / "recovery-v1").glob("*.snapshot"):
        try:
            if journal.read_bytes() == expected:
                return True
        except FileNotFoundError:
            pass  # The app can atomically replace or clear an obsolete snapshot.
    return False


class Desktop:
    def __init__(self, binary, out, fixture, renderer, scale, report,
                 window_size=None, require_x11_tiled=False):
        self.binary = binary
        self.out = out
        self.fixture = fixture
        self.renderer = renderer
        self.window_size = window_size
        self.require_x11_tiled = require_x11_tiled
        self.profile = fixture / "profile"
        self.report = report
        self.clip = None
        self.app = None
        self.log = None
        self.env = os.environ.copy()
        self.env.pop("WAYLAND_DISPLAY", None)
        self.env.pop("WAYLAND_SOCKET", None)
        self.env["LC_ALL"] = "C.UTF-8"
        self.env["FORMA_PROFILE_DIR"] = str(self.profile)
        self.env["FORMA_RENDERER"] = "auto" if renderer == "fallback" else renderer
        if renderer in {"vulkan", "fallback"}:
            self.env["WGPU_BACKEND"] = "vulkan"
        if renderer == "fallback":
            self.env.pop("VK_ICD_FILENAMES", None)
            self.env["VK_DRIVER_FILES"] = str(fixture / "unavailable-vulkan-driver.json")
        self.env["FORMA_SCALE"] = str(scale)
        for key in ("XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
                    "XDG_CACHE_HOME", "XDG_RUNTIME_DIR"):
            path = fixture / key.lower()
            path.mkdir(mode=0o700)
            self.env[key] = str(path)
        magick = shutil.which("magick")
        self.import_cmd = [magick, "import"] if magick else ["import"]
        self.identify_cmd = [magick, "identify"] if magick else ["identify"]
        self.decode_cmd = [magick] if magick else ["convert"]

    def renderer_message(self, path):
        text = path.read_text(encoding="utf-8", errors="replace")
        for line in text.splitlines():
            if self.renderer == "cpu" and "forma: renderer=cpu" in line:
                return line
            if (self.renderer == "fallback" and "forma: renderer=cpu" in line
                    and "forma: GPU unavailable:" in text):
                return line + " (after GPU unavailable)"
            if (self.renderer == "vulkan" and "forma: renderer=wgpu" in line
                    and "backend=Vulkan" in line):
                return line
        return None

    def start(self, path, phase, dirty=False):
        self.log = self.out / f"{phase}.log"
        with self.log.open("xb") as log:
            self.app = subprocess.Popen(
                [str(self.binary), str(path)],
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=subprocess.STDOUT,
                env=self.env,
            )

        def find_window():
            self.assert_alive()
            result = invoke("xdotool", "search", "--onlyvisible", "--name", "Forma IDE$")
            for window in result.stdout.decode().splitlines():
                status = self.title(window)
                if self.expected_title(path, dirty) == status:
                    return window
            return None

        window = wait_until(f"mapped X11 window for {path.name}", find_window)
        self.record(f"{phase}: mapped desktop window")
        actual_renderer = wait_until(f"{self.renderer} renderer declaration",
                                      lambda: self.renderer_message(self.log))
        self.report["renderers"].append({"phase": phase, "log": actual_renderer})
        invoke("xdotool", "windowfocus", window, check=True)
        if self.window_size is not None:
            width, height = self.window_size
            invoke("xdotool", "windowsize", "--sync", window, str(width), str(height),
                   check=True, timeout=10)
        return window

    def assert_alive(self):
        if self.app is None or self.app.poll() is not None:
            code = self.app.returncode if self.app else None
            details = self.log.read_text(encoding="utf-8", errors="replace")[-2000:]
            raise RuntimeError(f"Forma exited unexpectedly: {code}\n{details}")
        return True

    @staticmethod
    def title(window):
        result = invoke("xdotool", "getwindowname", window)
        return result.stdout.decode("utf-8", "replace").rstrip("\n")

    @staticmethod
    def expected_title(path, dirty):
        return f"{path.name}{'*' if dirty else ''}{CLEAN_TITLE_END}"

    def expect_title(self, window, path, dirty=False):
        expected = self.expected_title(path, dirty)
        wait_until(f"title {expected!r}",
                   lambda: self.assert_alive() and self.title(window) == expected)

    def keys(self, *keys):
        self.assert_alive()
        invoke("xdotool", "key", "--clearmodifiers", "--delay", "45", *keys,
               check=True)

    def type_text(self, text):
        self.assert_alive()
        invoke("xdotool", "type", "--clearmodifiers", "--delay", "20", "--", text,
               check=True)

    def set_clipboard(self, text):
        self.stop_clipboard()
        payload = text.encode("utf-8")
        self.clip = subprocess.Popen(
            ["xclip", "-selection", "clipboard", "-target", "UTF8_STRING", "-quiet"],
            stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        with self.clip.stdin as incoming:
            incoming.write(payload)
        wait_until(
            "own UTF-8 bytes visible via the system clipboard",
            lambda: (
                self.clip.poll() is None
                and invoke("xclip", "-selection", "clipboard", "-target",
                           "UTF8_STRING", "-out", timeout=2).stdout == payload
            ),
        )

    def paste_replacement(self, text):
        self.set_clipboard(text)
        self.keys("ctrl+a", "ctrl+v")

    def click_editor(self, window):
        geometry = invoke("xdotool", "getwindowgeometry", "--shell", window,
                          check=True).stdout.decode()
        values = dict(line.split("=", 1) for line in geometry.splitlines() if "=" in line)
        width, height = int(values["WIDTH"]), int(values["HEIGHT"])
        self.assert_alive()
        invoke("xdotool", "mousemove", "--window", window, str(width * 3 // 4),
               str(height // 2), "click", "1", check=True)

    def open_from_ui(self, window, path):
        self.keys("ctrl+o", "ctrl+a")
        self.type_text(str(path))
        self.keys("Return")
        self.expect_title(window, path)

    def capture(self, window, name):
        out = self.out / f"{name}.png"
        sample_width, sample_height = 192, 108

        def fresh_present():
            self.assert_alive()
            try:
                capture = invoke(
                    *self.import_cmd, "-window", window, "-define",
                    "png:compression-level=1", str(out), timeout=20,
                )
                if capture.returncode != 0:
                    return None
                geometry = invoke(*self.identify_cmd, "-ping", "-format", "%w %h",
                                  str(out), timeout=8)
                if geometry.returncode != 0:
                    return None
                width, height = map(int, geometry.stdout.split())
                if (width < 320 or height < 240 or
                        (self.window_size is not None and (width, height) != self.window_size)):
                    return None
                # A deterministic small grid avoids a full 4K unique-color
                # histogram, which is slow and contention-prone on CI.
                sample = invoke(
                    *self.decode_cmd, str(out), "-sample", f"{sample_width}x{sample_height}!",
                    "-alpha", "off", "-depth", "8", "rgb:-", timeout=16,
                )
                data = sample.stdout
                if sample.returncode != 0 or len(data) != 3 * sample_width * sample_height:
                    return None
                colors = len(set(zip(data[0::3], data[1::3], data[2::3])))
                if colors < 8:
                    return None
                # XGetImage can see the old frame in the top-left of a new,
                # larger X11 window. Carbon has a nonblack background, including
                # at the far-right and bottom. Check those regions were painted.
                probes = [(sample_width - 2, sample_height // 2),
                          (sample_width - 2, sample_height - 1),
                          (sample_width // 2, sample_height - 1)]
                for x, y in probes:
                    pos = 3 * (y * sample_width + x)
                    if max(data[pos:pos + 3]) < 12:
                        return None
                return width, height, colors
            except subprocess.TimeoutExpired:
                return None

        width, height, colors = wait_until(f"fully repainted frame {name}", fresh_present)
        if self.require_x11_tiled:
            wait_until("bounded X11 tiled transport after GPU/SHM are unavailable",
                       lambda: self.assert_alive() and "transport=x11-tiled" in
                       self.log.read_text(encoding="utf-8", errors="replace"))
        self.report["screenshots"].append({
            "file": out.name, "width": width, "height": height,
            "sampled_colors": colors, "color_sample_grid": [sample_width, sample_height],
            "sha256": hashlib.sha256(out.read_bytes()).hexdigest(),
        })

    def record(self, passed):
        self.report["passed"].append(passed)
        print(f"PASS {passed}", flush=True)

    def stop_clipboard(self):
        if self.clip is not None:
            if self.clip.poll() is None:
                self.clip.terminate()
            self.clip.wait(timeout=5)
            self.clip = None

    def close(self, window):
        close_window(window)
        status = self.app.wait(timeout=TIMEOUT_SECONDS)
        require(status == 0, f"Normal X11 window close exited {status}")
        self.app = None

    def crash(self):
        self.assert_alive()
        self.app.kill()
        status = self.app.wait(timeout=10)
        require(status == -signal.SIGKILL, f"Expected SIGKILL {-signal.SIGKILL}, saw {status}")
        self.app = None

    def cleanup(self):
        if self.app is not None:
            if self.app.poll() is None:
                self.app.kill()
            self.app.wait(timeout=10)
        self.stop_clipboard()


def exercise(desktop):
    decoy = desktop.fixture / "native-start.rs"
    target = desktop.fixture / "acceptance draft.rs"
    decoy.write_text("// This is a QA-only file.\n", encoding="utf-8")
    initial_bytes, edited_bytes, recovered_bytes = map(wire_bytes, (ORIGINAL, EDIT, UNSAVED))
    target.write_bytes(initial_bytes)
    window = desktop.start(decoy, "01-start")
    desktop.capture(window, "01-start")
    desktop.open_from_ui(window, target)
    desktop.capture(window, "02-opened")
    desktop.record("opened a different real document with Ctrl+O and typed its path")

    desktop.click_editor(window)
    desktop.type_text("Q")
    desktop.expect_title(window, target, dirty=True)
    desktop.keys("ctrl+z")
    desktop.expect_title(window, target)
    desktop.record("X11 click and keyboard input reached the editor; Undo cleared the change")

    desktop.paste_replacement(EDIT)
    desktop.expect_title(window, target, dirty=True)
    require(target.read_bytes() == initial_bytes, "Edit modified target before Save")
    desktop.keys("ctrl+z")
    desktop.expect_title(window, target)
    desktop.keys("ctrl+s")
    desktop.expect_title(window, target)
    require(target.read_bytes() == initial_bytes, "Undo then Save changed original bytes")
    desktop.keys("ctrl+shift+z")
    desktop.expect_title(window, target, dirty=True)
    desktop.capture(window, "03-edited")
    desktop.keys("ctrl+s")
    wait_until("exact edited bytes on disk", lambda: target.read_bytes() == edited_bytes)
    desktop.expect_title(window, target)
    desktop.capture(window, "04-saved")
    desktop.record("Unicode OS clipboard, Undo, Redo and Save preserved BOM/CRLF/no final LF")
    desktop.close(window)

    window = desktop.start(target, "05-reopen")
    desktop.capture(window, "05-reopened")
    require(target.read_bytes() == edited_bytes, "Saved bytes differ on reopen")
    desktop.record("process closed normally, restarted and reopened the saved file")

    desktop.click_editor(window)
    desktop.paste_replacement(UNSAVED)
    desktop.expect_title(window, target, dirty=True)
    require(target.read_bytes() == edited_bytes, "Unsaved change overwrote backing file")
    wait_until("durable journal for exact unsaved bytes",
               lambda: matches_snapshot(desktop.profile, edited_bytes, recovered_bytes))
    desktop.crash()
    require(target.read_bytes() == edited_bytes, "Backing file changed on SIGKILL")
    window = desktop.start(target, "06-recover", dirty=True)
    desktop.capture(window, "06-recovered")
    require(target.read_bytes() == edited_bytes, "Opening recovery overwrote backing file")
    desktop.keys("ctrl+s")
    wait_until("exact recovered bytes on disk after user saves",
               lambda: target.read_bytes() == recovered_bytes)
    desktop.expect_title(window, target)
    desktop.close(window)
    desktop.record("SIGKILL and restart restored exact unsaved bytes without modifying source until Save")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/forma-ide"))
    parser.add_argument("--out", type=Path, required=True, help="new directory for native PNGs and logs")
    parser.add_argument("--renderer", choices=("cpu", "vulkan", "fallback"), required=True)
    parser.add_argument("--scale", type=float, default=1.0, choices=(1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0))
    parser.add_argument("--window-size", metavar="WIDTHxHEIGHT",
                        help="force the real X11 window to these physical pixel dimensions")
    parser.add_argument("--require-x11-tiled", action="store_true",
                        help="require the bounded CPU transport on an X11 server without SHM")
    args = parser.parse_args()
    size = None
    if args.window_size is not None:
        if not re.fullmatch(r"[1-9]\d{2,3}x[1-9]\d{2,3}", args.window_size):
            parser.error("--window-size must be WIDTHxHEIGHT in pixels")
        size = tuple(map(int, args.window_size.split("x")))
    if args.require_x11_tiled and (size is None or args.renderer == "vulkan"):
        parser.error("--require-x11-tiled expects a CPU scenario and explicit --window-size")
    require(sys.platform == "linux", "The X11 native driver currently runs on Linux")
    require(os.environ.get("DISPLAY"), "Run on a dedicated X11 display (e.g. xvfb-run)")
    require(shutil.which("xdotool") and shutil.which("xclip"), "Install xdotool and xclip")
    require(shutil.which("magick") or all(map(shutil.which, ("import", "identify", "convert"))),
            "Install ImageMagick")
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
        "xdotool_version": invoke("xdotool", "--version").stdout.decode().strip(),
        "binary_sha256": digest,
        "git_sha": git.stdout.decode().strip() if git.returncode == 0 else None,
        "git_worktree_clean": not git_status.stdout if git_status.returncode == 0 else None,
        "requested_renderer": args.renderer,
        "scale_override": args.scale,
        "requested_window_size": size,
        "required_x11_tiled_transport": args.require_x11_tiled,
        "scope": "Native X11 desktop E2E; Xvfb does not constitute a physical DPI/IME/latency test.",
        "renderers": [],
        "passed": [],
        "screenshots": [],
    }
    try:
        with tempfile.TemporaryDirectory(prefix="forma-qa-native-") as directory:
            desktop = Desktop(binary, out, Path(directory), args.renderer, args.scale, report,
                              window_size=size, require_x11_tiled=args.require_x11_tiled)
            try:
                exercise(desktop)
            finally:
                desktop.cleanup()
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
