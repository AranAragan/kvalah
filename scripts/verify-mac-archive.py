"""Check the shipped ZIP and an optional native extraction without executing it."""

import argparse
import hashlib
import json
import os
import plistlib
import posixpath
import stat
import struct
import sys
import unicodedata
import zipfile
import zlib
from pathlib import Path, PurePosixPath


ROOT = PurePosixPath("kvalah.app")
FRAMEWORKS = ROOT / "Contents/Frameworks"
CPU_TYPES = {"arm64": 0x0100000C, "x64": 0x01000007}
MACHO64 = 0xFEEDFACF
CODE_SIGNATURE = 0x1D


def require(condition, message):
    if not condition:
        raise ValueError(message)


def members(archive):
    found = {}
    normalized = set()
    for info in archive.infolist():
        name = info.filename.rstrip("/")
        item = PurePosixPath(name)
        key = unicodedata.normalize("NFC", name).casefold()
        require(name == item.as_posix() and ".." not in item.parts and not any(c in name for c in "\\:\0"),
                f"Invalid ZIP member path: {info.filename}")
        require(item.parts and item.parts[0] in (ROOT.name, "__MACOSX") and key not in normalized,
                f"Unexpected or duplicate ZIP member: {name}")
        normalized.add(key)
        mode = info.external_attr >> 16
        if item.parts[0] == "__MACOSX":
            require(not stat.S_ISLNK(mode), f"Unexpected metadata symlink: {name}")
            continue
        require(info.create_system == 3 and (stat.S_ISREG(mode) or stat.S_ISDIR(mode) or stat.S_ISLNK(mode)),
                f"Missing Unix type or permissions: {name}")
        found[item] = info
    require(ROOT in found and stat.S_ISDIR(found[ROOT].external_attr >> 16), "ZIP has no top-level kvalah.app directory")
    return found


def macho_info(stream):
    header = stream.read(32)
    if header[:4] != struct.pack("<I", MACHO64):
        return None
    require(len(header) == 32, "Truncated Mach-O header")
    _, cpu, _, filetype, count, size, _, _ = struct.unpack("<8I", header)
    require(size <= 1024**2 and count <= size // 8, "Invalid Mach-O load command table")
    commands = stream.read(size)
    require(len(commands) == size, "Truncated Mach-O load commands")
    offset = 0
    signature = None
    for _ in range(count):
        command, length = struct.unpack_from("<2I", commands, offset)
        require(length >= 8 and offset + length <= size, "Invalid Mach-O load command")
        if command == CODE_SIGNATURE:
            require(length >= 16, "Invalid Mach-O signature command")
            signature = struct.unpack_from("<2I", commands, offset + 8)
        offset += length
    if signature is None:
        return {"cpu_type": cpu, "type": filetype, "signature": None}
    offset, size = signature
    require(12 <= size <= 16 * 1024**2, "Invalid Mach-O signature size")
    stream.seek(offset)
    blob = stream.read(size)
    magic, length, count = struct.unpack_from(">3I", blob)
    require(magic == 0xFADE0CC0 and length <= len(blob) and 12 + 8 * count <= length, "Invalid Mach-O signature")
    slots = dict(struct.unpack_from(">2I", blob, 12 + 8 * i) for i in range(count))
    directory = slots.get(0)
    require(directory is not None and directory <= length - 44, "Missing CodeDirectory")
    magic, size, version, flags, _, identifier = struct.unpack_from(">6I", blob, directory)
    require(magic == 0xFADE0C02 and size <= length - directory and identifier < size, "Invalid CodeDirectory")
    team_offset = struct.unpack_from(">I", blob, directory + 48)[0] if version >= 0x20200 and size >= 52 else 0
    team = blob[directory + team_offset:directory + size].split(b"\0", 1)[0].decode() if team_offset else None
    cms = slots.get(0x10000)
    cms_bytes = struct.unpack_from(">I", blob, cms + 4)[0] - 8 if cms is not None and cms + 8 <= length else 0
    return {"cpu_type": cpu, "type": filetype, "signature": {"ad_hoc": bool(flags & 2),
            "hardened_runtime": bool(flags & 0x10000), "team_id": team, "cms_bytes": cms_bytes,
            "entitlements": 5 in slots or 7 in slots}}


def zip_crc(file):
    crc = 0
    with file.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            crc = zlib.crc32(chunk, crc)
    return crc


def check_extracted(root, entries, links):
    require(root.is_dir() and not root.is_symlink(), "Extracted application is missing")
    root = root.resolve()
    for name, info in entries.items():
        target = root.joinpath(*name.parts[1:])
        expected = info.external_attr >> 16
        require(target.exists() or target.is_symlink(), f"Missing after extraction: {name}")
        actual = target.lstat().st_mode
        require(stat.S_IFMT(actual) == stat.S_IFMT(expected), f"Unix file type changed after extraction: {name}")
        if stat.S_ISLNK(expected):
            require(os.readlink(target) == links[name], f"Symlink target changed after extraction: {name}")
            require(target.resolve(strict=True).is_relative_to(root), f"Symlink leaves extracted application: {name}")
        else:
            require(stat.S_IMODE(actual) == stat.S_IMODE(expected), f"Unix permissions changed after extraction: {name}")
            if stat.S_ISREG(expected):
                require(target.stat().st_size == info.file_size and zip_crc(target) == info.CRC,
                        f"File contents changed after extraction: {name}")


def inspect(file, version, architecture, extracted=None):
    with zipfile.ZipFile(file) as archive:
        entries = members(archive)
        links = {}
        machos = {}
        for name, info in entries.items():
            mode = info.external_attr >> 16
            if stat.S_ISLNK(mode):
                require(0 < info.file_size <= 4096, f"Invalid ZIP symlink size: {name}")
                target = archive.read(info).decode("utf8")
                resolved = PurePosixPath(posixpath.normpath(posixpath.join(name.parent.as_posix(), target)))
                require(not any(c in target for c in "\\:\0") and resolved.is_relative_to(ROOT), f"Symlink leaves ZIP application: {name}")
                links[name] = target
            elif stat.S_ISREG(mode):
                with archive.open(info) as stream:
                    binary = macho_info(stream)
                if binary is not None:
                    require(binary["cpu_type"] == CPU_TYPES[architecture], f"Wrong Mach-O architecture: {name}")
                    if binary["type"] == 2:
                        require(mode & stat.S_IXUSR, f"Missing execute permission in ZIP: {name}")
                    require(binary["signature"] is not None, f"Mach-O is unsigned: {name}")
                    machos[name] = {"mode": oct(stat.S_IMODE(mode)), **binary}

        for name in entries:
            require(not any(parent in links for parent in name.parents), f"ZIP writes through a symlink: {name}")
        bundle_names = [ROOT, *sorted(name for name in entries if name.parent == FRAMEWORKS and name.suffix == ".app")]
        required_helpers = {FRAMEWORKS / f"kvalah Helper{suffix}.app" for suffix in ("", " (GPU)", " (Renderer)")}
        require(required_helpers.issubset(bundle_names), "Missing Electron Helper bundle")
        bundle_identifiers = set()
        app_version = version.split("-")[0].split("+")[0]
        for name in bundle_names:
            plist = plistlib.loads(archive.read(str(name / "Contents/Info.plist")))
            executable = plist.get("CFBundleExecutable")
            require(executable == name.stem and plist.get("CFBundlePackageType") == "APPL",
                    f"Invalid CFBundleExecutable or CFBundlePackageType: {name}")
            binary = name / "Contents/MacOS" / executable
            require(binary in machos and machos[binary]["type"] == 2, f"Bundle executable missing or not Mach-O: {binary}")
            identifier = plist.get("CFBundleIdentifier", "")
            require(identifier not in bundle_identifiers and (identifier == "kvalah.Desktop" if name == ROOT else identifier.startswith("kvalah.Desktop.helper")),
                    f"Unexpected or duplicate bundle identifier: {name}")
            bundle_identifiers.add(identifier)
            if name == ROOT:
                for key in ("CFBundleVersion", "CFBundleShortVersionString"):
                    require(plist.get(key) == app_version, f"Wrong {key}: {plist.get(key)}")

        frameworks = [name for name in entries if name.parent == FRAMEWORKS and name.suffix == ".framework"]
        electron = FRAMEWORKS / "Electron Framework.framework"
        require(electron in frameworks, "Electron Framework is missing")
        for framework in frameworks:
            current = links.get(framework / "Versions/Current")
            require(current and "/" not in current and framework / "Versions" / current in entries,
                    f"Invalid framework Versions/Current link: {framework}")
            require(framework / "Versions" / current / framework.stem in machos, f"Missing framework Mach-O: {framework}")
            names = [framework.stem, "Resources", *(["Helpers", "Libraries"] if framework == electron else [])]
            for name in names:
                require(links.get(framework / name) == f"Versions/Current/{name}", f"Lost framework symlink: {framework / name}")
                require(framework / "Versions" / current / name in entries, f"Framework symlink target is missing: {framework / name}")

        packaged = json.loads(archive.read(str(ROOT / "Contents/Resources/app/package.json")))
        require(packaged.get("version") == version, "Application package.json version differs from requested version")
        bad = archive.testzip()
        require(bad is None, f"Invalid ZIP data CRC: {bad}")
        if extracted is not None:
            check_extracted(extracted, entries, links)
    digest = hashlib.sha256()
    with file.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return {"zip": file.name, "sha256": digest.hexdigest(), "app_version": version, "architecture": architecture,
            "members": len(entries), "symlinks": len(links), "helper_bundles": len(bundle_names) - 1,
            "extracted_tree_verified": extracted is not None, "mach_o": {str(k): v for k, v in machos.items()}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("zip", type=Path)
    parser.add_argument("version")
    parser.add_argument("architecture", choices=CPU_TYPES)
    parser.add_argument("--extracted", type=Path)
    args = parser.parse_args()
    try:
        print(json.dumps(inspect(args.zip, args.version, args.architecture, args.extracted), indent=2))
    except (ValueError, OSError, KeyError, struct.error, zipfile.BadZipFile) as error:
        sys.exit(f"macOS ZIP verification failed: {error}")


if __name__ == "__main__":
    main()
