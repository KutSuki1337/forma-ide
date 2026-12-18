#!/usr/bin/env python3
"""Build a code-only portable ZIP; macOS gets a local unsigned .app bundle."""

import argparse
from datetime import datetime, timezone
from hashlib import file_digest, sha256
import os
from pathlib import Path, PurePosixPath
import plistlib
import shutil
import stat
import subprocess
import sys
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
BINS = ("forma-ide", "forma-db", "forma-http", "forma-review", "forma-ext", "forma-lang", "forma-ask", "forma-search")
MACH = {b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf", b"\xce\xfa\xed\xfe",
        b"\xfe\xed\xfa\xce", b"\xca\xfe\xba\xbe", b"\xca\xfe\xba\xbf",
        b"\xbe\xba\xfe\xca", b"\xbf\xba\xfe\xca"}

def digest(path):
    with path.open("rb") as source:
        return file_digest(source, sha256).hexdigest()

def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT, timeout=30).strip().decode("utf-8")

def host():
    if sys.platform == "win32":
        return "windows", ".exe"
    if sys.platform == "darwin":
        return "macos", ""
    if sys.platform == "linux":
        return "linux", ""
    raise ValueError("portable packaging is unavailable on this OS")

def copy_exe(source, dest, system):
    if source.is_symlink() or not source.is_file():
        raise ValueError("missing regular release binary")
    with source.open("rb") as binary:
        magic = binary.read(4)
    if not ((system == "windows" and magic.startswith(b"MZ"))
            or (system == "linux" and magic == b"\x7fELF")
            or (system == "macos" and magic in MACH)):
        raise ValueError("release binary does not match the host package format")
    shutil.copyfile(source, dest)
    dest.chmod(0o755)

def payload(stage, system, suffix, release, revision, version):
    base = stage / ("Forma IDE.app" if system == "macos" else "forma-ide")
    executables = base / ("Contents/MacOS" if system == "macos" else "bin")
    notices = base / ("Contents/Resources" if system == "macos" else "")
    executives = []
    executables.mkdir(parents=True)
    notices.mkdir(exist_ok=True, parents=True)
    for name in BINS:
        dest = executables / (name + suffix)
        copy_exe(release / (name + suffix), dest, system)
        executives.append(dest.relative_to(stage).as_posix())
    for name in ("LICENSE", "NOTICE"):
        shutil.copyfile(ROOT / name, notices / name)
    (notices / "SOURCE_COMMIT").write_bytes((revision + "\n").encode())
    if system == "macos":
        # No notarization, certificate, or masquerading as an official release.
        (base / "Contents" / "Info.plist").write_bytes(plistlib.dumps({
            "CFBundleDevelopmentRegion": "en",
            "CFBundleDisplayName": "Forma IDE",
            "CFBundleExecutable": "forma-ide",
            "CFBundleIdentifier": "dev.forma-ide.local",
            "CFBundleName": "Forma IDE",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": version,
            "CFBundleVersion": version,
            "NSHighResolutionCapable": True,
        }, sort_keys=True))
    manifest = notices / "SHA256SUMS"
    entries = sorted((p for p in base.rglob("*") if p.is_file()),
                     key=lambda p: p.relative_to(base).as_posix())
    manifest.write_bytes("".join(
        f"{digest(p)}  {p.relative_to(base).as_posix()}\n" for p in entries
    ).encode())
    return executives, manifest.relative_to(stage).as_posix()

def pack(stage, path, stamp):
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED,
                         compresslevel=6, allowZip64=True) as out:
        for f in sorted(stage.rglob("*"), key=lambda item: item.relative_to(stage).as_posix()):
            if not f.is_file() or f.is_symlink():
                continue
            entry = zipfile.ZipInfo(f.relative_to(stage).as_posix(), stamp)
            mode = 0o755 if f.parent.name in ("MacOS", "bin") else 0o644
            entry.create_system = 3
            entry.external_attr = (stat.S_IFREG | mode) << 16
            entry.compress_type = zipfile.ZIP_DEFLATED
            entry.file_size = f.stat().st_size
            with out.open(entry, "w") as member, f.open("rb") as source:
                shutil.copyfileobj(source, member, length=1024 * 1024)

def safe_member(path):
    name = PurePosixPath(path)
    if not path or "\\" in path or ":" in path or name.is_absolute() or ".." in name.parts:
        raise ValueError("invalid archive member")
    return name

def smoke(archive, executables, manifest, revision):
    with tempfile.TemporaryDirectory(prefix="forma portable smoke ") as tmp:
        base = Path(tmp) / "Проверка 检查"
        base.mkdir()
        with zipfile.ZipFile(archive) as source:
            manifest_path = PurePosixPath(manifest)
            allowed = dict.fromkeys(executables, 0o755)
            for name in ("SHA256SUMS", "SOURCE_COMMIT", "LICENSE", "NOTICE"):
                allowed[(manifest_path.parent / name).as_posix()] = 0o644
            if manifest_path.parent.name == "Resources":
                allowed[(manifest_path.parent.parent / "Info.plist").as_posix()] = 0o644
            items = source.infolist()
            if len(items) != len(allowed) or {i.orig_filename for i in items} != allowed.keys():
                raise ValueError("unexpected archive payload")
            for item in items:
                mode = (item.external_attr >> 16) & 0xFFFF
                if item.create_system != 3 or mode != (stat.S_IFREG | allowed[item.orig_filename]):
                    raise ValueError("invalid archive member mode")
            for item in items:
                dest = base / item.filename
                dest.parent.mkdir(parents=True, exist_ok=True)
                with source.open(item) as raw, dest.open("xb") as writer:
                    shutil.copyfileobj(raw, writer, length=1024 * 1024)
                dest.chmod((item.external_attr >> 16) & 0o777)
        root = base / PurePosixPath(manifest).parts[0]
        manifest_file = base / manifest
        checked = set()
        for row in manifest_file.read_text(encoding="utf-8").splitlines():
            expected, name = row.split("  ", 1)
            name = safe_member(name).as_posix()
            if name in checked or digest(root / name) != expected:
                raise ValueError("package checksum mismatch")
            checked.add(name)
        extracted = {p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file()}
        if extracted != checked | {manifest_file.relative_to(root).as_posix()}:
            raise ValueError("unexpected archive payload")
        if (manifest_file.parent / "SOURCE_COMMIT").read_text(encoding="utf-8").strip() != revision:
            raise ValueError("incorrect package revision")
        ide = base / executables[BINS.index("forma-ide")]
        ask = base / executables[BINS.index("forma-ask")]
        search = base / executables[BINS.index("forma-search")]
        sample = base / "Sample project"
        sample.mkdir()
        (sample / "fixture.txt").write_text("α package-probe\n", encoding="utf-8")
        for command, marker in (([ide, "--version"], b"Forma IDE"),
                                ([ide, "lang", "languages"], b"python"),
                                ([ask, "--help"], b"forma-ask"),
                                ([search, sample, "package-probe"], b'"byte_offset":3'),
                                ([ide, "search", sample, "package-probe"], b'"file":"fixture.txt"')):
            reply = subprocess.run(command, cwd=base, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL, timeout=15, check=True)
            if marker not in reply.stdout:
                raise ValueError("extracted executable did not respond as expected")

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path, help="new .zip file in an existing directory")
    parser.add_argument("--smoke", action="store_true", help="verify the extracted executables")
    args = parser.parse_args()
    if args.archive.suffix != ".zip" or not args.archive.is_absolute() or args.archive.exists():
        raise ValueError("select a new absolute pathname ending in .zip")
    if git("status", "--porcelain", "--untracked-files=all"):
        raise ValueError("packaging requires a clean checkout")
    revision = git("rev-parse", "HEAD")
    date = int(git("show", "-s", "--format=%ct", revision))
    stamp = datetime.fromtimestamp(max(315532800, min(4354819198, date)),
                                   timezone.utc).timetuple()[:6]
    system, suffix = host()
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(ROOT / "target")
    subprocess.run(["cargo", "build", "--locked", "--workspace", "--release"],
                   cwd=ROOT, env=env, check=True)
    if git("rev-parse", "HEAD") != revision or git("status", "--porcelain", "--untracked-files=all"):
        raise ValueError("checkout changed during package build")
    release = ROOT / "target" / "release"
    version = subprocess.check_output([str(release / ("forma-ide" + suffix)), "--version"],
                                      cwd=ROOT, timeout=15).decode("utf-8").strip().split()[-1]
    if not version or not all(c.isdigit() or c == "." for c in version):
        raise ValueError("invalid package version")
    with tempfile.TemporaryDirectory(prefix="forma-package-", dir=args.archive.parent) as tmp:
        root = Path(tmp)
        stage = root / "payload"
        executable_files, manifest = payload(stage, system, suffix, release, revision, version)
        candidate = root / "candidate.zip"
        pack(stage, candidate, stamp)
        if args.smoke:
            smoke(candidate, executable_files, manifest, revision)
        # Atomic no-overwrite publication; fail closed on unsupported volumes.
        os.link(candidate, args.archive, follow_symlinks=False)
        print(f"Portable ZIP SHA-256 {digest(candidate)}")

if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        # Keep environment paths and raw subprocess details out of diagnostics.
        sys.exit(f"Forma portable package failed ({type(error).__name__})")
