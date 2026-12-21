#!/usr/bin/env python3
"""CI runner for native gates. Public output is restricted to fixed status categories."""

import argparse
import ctypes
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

MODES = {
    "cpu": ("1920x1080x24", "native_x11.py", "--renderer", "cpu"),
    "cpu-300": ("3840x2160x24", "native_x11.py", "--renderer", "cpu", "--scale", "3"),
    "vulkan": ("1920x1080x24", "native_x11.py", "--renderer", "vulkan"),
    "fallback": ("1920x1080x24", "native_x11.py", "--renderer", "fallback"),
    "hex": ("1920x1080x24", "native_hex_x11.py", "--renderer", "cpu"),
    "fold-find": ("1920x1080x24", "native_fold_find.py"),
    "column": ("1920x1080x24", "native_column_selection.py"),
    "regex-find": ("1920x1080x24", "native_regex_find.py"),
    "cpu-4k": ("3840x2160x24", "native_x11.py", "--renderer", "cpu",
               "--window-size", "3840x2160", "--require-x11-tiled"),
}


def stage(directory, value):
    (directory / "phase").write_text(value, encoding="ascii")


def child(mode, directory):
    stage(directory, "X11_CONNECTION")
    if subprocess.run(["xdpyinfo"], stdout=subprocess.DEVNULL,
                      stderr=subprocess.DEVNULL, timeout=10).returncode:
        return 1
    stage(directory, "XKB_RUNTIME")
    try:
        for lib in ("libX11-xcb.so.1", "libxcb-xkb.so.1", "libxkbcommon-x11.so.0"):
            ctypes.CDLL(lib)
    except OSError:
        return 1
    stage(directory, "NATIVE_TEST")
    _, script, *args = MODES[mode]
    driver = Path(__file__).with_name(script)
    command = [sys.executable, str(driver), *args]
    if mode in {"fold-find", "column", "regex-find"}:
        binary = driver.resolve().parents[1] / "target" / "release" / "forma-ide"
        command += ["--binary", str(binary)]
    else:
        command += ["--out", str(directory / "native")]
    if mode == "hex":
        command += ["--fixture-parent", str(directory)]
    status = subprocess.run(command, timeout=240, check=False).returncode
    if status != 0 or mode != "cpu":
        return status
    stage(directory, "DIAGNOSTIC_JUMP")
    binary = driver.resolve().parents[1] / "target" / "release" / "forma-ide"
    diagnostic = driver.with_name("native_diagnostic_jump.py")
    return subprocess.run([sys.executable, str(diagnostic), "--binary", str(binary)],
                          timeout=75, check=False).returncode


def failure(directory):
    status = (directory / "phase").read_text(encoding="ascii") if (
        directory / "phase"
    ).is_file() else "DISPLAY_START"
    if status == "DIAGNOSTIC_JUMP":
        return status
    if status in {"DISPLAY_START", "X11_CONNECTION", "XKB_RUNTIME"}:
        if status == "DISPLAY_START":
            log = (directory / "display.log")
            text = log.read_text(encoding="utf-8", errors="replace").lower() if log.is_file() else ""
            if "font" in text and "fixed" in text:
                return "X11_CORE_FONTS"
            if "xkeyboard" in text or "keymap" in text or "xkbcomp" in text:
                return "X11_KEYMAP_SETUP"
            if "xauth" in text:
                return "X11_AUTH_SETUP"
        return status
    run_log = directory / "check.log"
    text = run_log.read_text(encoding="utf-8", errors="replace").lower() if run_log.is_file() else ""
    if "xkbcommon" in text or "xkb extension" in text:
        return "APP_XKB_INIT"
    if "mapped x11 window" in text or "exited unexpectedly" in text:
        return "APP_WINDOW_OR_PROCESS"
    if "renderer declaration" in text or "x11-tiled" in text:
        return "RENDERER_SELECTION"
    if "repainted frame" in text or "imagemagick" in text:
        return "FRAME_CAPTURE"
    if "clipboard" in text:
        return "CLIPBOARD_OR_INPUT"
    if "snapshot" in text or "journal" in text:
        return "CRASH_RECOVERY"
    if "title" in text:
        return "EDITOR_INPUT"
    return "NATIVE_TEST_ASSERTION"



def hex_context(directory):
    """Emit only closed-set fields from the controlled test; never a source path or raw log."""
    try:
        report = json.loads((directory / "native" / "report.json").read_text(encoding="utf-8"))
        case = report["hex_case"]
        gib = case["gib"]
        phase = case["phase"]
        kinds = {"early_exit", "clean_close"}
        phases = {"fixture", "prepare_app", "launch_open", "first_byte", "middle", "hole", "end",
                  "read_only", "clean_close", "verify_source", "passed"}
        classes = {"x11_reset", "x11_display", "xkb", "frame_present", "file_io", "rust_panic",
                   "app_message", "empty"}
        if case["fixture"] != "sparse" or type(gib) is not int or gib not in {10, 100, 101}:
            return " HEX_CONTEXT_UNAVAILABLE"
        result = f" fixture=sparse gib={gib} phase={phase if phase in phases else 'unknown'}"
        kind = case.get("exit_kind")
        if kind in kinds:
            result += f" exit_kind={kind}"
            code = case.get("exit_code")
            if type(code) is int and -127 <= code <= 255:
                result += f" exit_code={code}"
            category = case.get("stderr_class")
            if category in classes:
                result += f" stderr_class={category}"
        return result
    except (OSError, ValueError, TypeError, KeyError):
        return " HEX_CONTEXT_UNAVAILABLE"


def run(mode):
    tools = ("xvfb-run", "Xvfb", "xauth", "xkbcomp", "xdpyinfo", "xdotool", "xclip")
    if not all(map(shutil.which, tools)):
        return "QA_TOOLS"
    if sys.version_info < (3, 11):
        return "PYTHON_RUNTIME"
    env = dict(os.environ, LC_ALL="C.UTF-8", PYTHONDONTWRITEBYTECODE="1")
    if mode == "vulkan":
        drivers = sorted(Path("/usr/share/vulkan/icd.d").glob("lvp_icd*.json"))
        if not drivers:
            return "VULKAN_ICD"
        env["VK_DRIVER_FILES"] = str(drivers[0])
    with tempfile.TemporaryDirectory(prefix="forma-ci-x11-") as work:
        directory = Path(work)
        stage(directory, "DISPLAY_START")
        screen = MODES[mode][0]
        # Keep the display alive when the hex gate replaces its final X11 client.
        server = f"-screen 0 {screen} -dpi 96 -nolisten tcp -noreset"
        if mode == "cpu-4k":
            server += " -extension MIT-SHM"
        cmd = ["xvfb-run", "-a", "-e", str(directory / "display.log"), "-s", server,
               sys.executable, str(Path(__file__).resolve()), mode, "--child", str(directory)]
        try:
            with (directory / "check.log").open("xb") as log:
                code = subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT, env=env,
                                      timeout=330, check=False).returncode
        except subprocess.TimeoutExpired:
            return "QA_TIMEOUT"
        except OSError:
            return "QA_STARTUP"
        if code == 0:
            return None
        detail = hex_context(directory) if mode == "hex" else ""
        return failure(directory) + detail


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scenario", choices=MODES)
    parser.add_argument("--child", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.child:
        # This process is invoked only by its wrapper, which redirects both
        # streams and does not publish test output.
        raise SystemExit(child(args.scenario, args.child))
    try:
        problem = run(args.scenario)
    except Exception:
        problem = "QA_INFRASTRUCTURE"
    if args.scenario == "cpu" and not problem:
        print("FORMA_QA diagnostic-jump: PASS (Rust/Python, UTF-8/UTF-16BE)", flush=True)
    print(f"FORMA_QA {args.scenario}: {'FAIL ' + problem if problem else 'PASS'}", flush=True)
    raise SystemExit(1 if problem else 0)
