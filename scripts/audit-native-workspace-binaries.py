#!/usr/bin/env python3
"""Check binary and symbol inputs before packaging or signing."""
import argparse
import hashlib
import json
import re
import struct
from pathlib import Path

RULES = {
    "windows_home": rb"(?i)\b[a-z]:[\\/]+(?:users|documents and settings)[\\/]+[^\x00-\x20\\/]+[\\/]",
    "unix_home": rb"(?i)/(?:users|home)/[^\x00-\x20/]+/",
    "assistant_name": rb"(?<![A-Za-z0-9_])(?:ChatGPT|Codex|Grok|chatgpt|codex|grok)(?![A-Za-z0-9_])",
    "secret_token": rb"(?:-----BEGIN (?:OPENSSH |RSA |EC |ENCRYPTED )?PRIVATE KEY-----\r?\n[A-Za-z0-9+/]{20,}|github_pat_[A-Za-z0-9_]{30,}|gh[pousr]_[A-Za-z0-9]{30,})",
}
ASCII_RULES = {name: re.compile(expression) for name, expression in RULES.items()}
UTF16_RUN = re.compile(rb"(?:[\x20-\x7e]\x00){7,}")


def compiler_panic_collision(binary, offset):
    # A Rust panic string can be followed by a Location pointer whose first
    # byte is an ASCII letter. Recognize this case only in a verified PE image.
    text = b"internal error: entered unreachable code"
    end = offset + len(b"code")
    if binary[end - len(text):end] != text or binary[:2] != b"MZ":
        return False
    try:
        pe = struct.unpack_from("<I", binary, 0x3C)[0]
        if binary[pe:pe + 4] != bytes.fromhex("50450000") or struct.unpack_from("<H", binary, pe + 24)[0] != 0x20B:
            return False
        sections = struct.unpack_from("<H", binary, pe + 6)[0]
        optional = struct.unpack_from("<H", binary, pe + 20)[0]
        base = struct.unpack_from("<Q", binary, pe + 48)[0]
        address, size = struct.unpack_from("<QQ", binary, end)
        if not 4 <= size <= 4096:
            return False
        for index in range(min(sections, 96)):
            row = pe + 24 + optional + index * 40
            virtual, length, file_offset = struct.unpack_from("<III", binary, row + 12)
            delta = address - base - virtual
            if binary[row:row + 8].startswith(b".rdata") and 0 <= delta <= length - size:
                start = file_offset + delta
                source = binary[start:start + size]
                return len(source) == size and source.endswith(b".rs") and all(32 <= c <= 126 for c in source)
    except struct.error:
        return False
    return False


def inspect(path):
    binary = path.read_bytes()
    hits = []
    counts = {}
    collisions = []

    def record(data, encoding, base, stride):
        for name, expression in ASCII_RULES.items():
            for match in expression.finditer(data):
                if (name == "assistant_name" and encoding == "ascii" and match.group() == b"codex"
                        and compiler_panic_collision(binary, match.start())):
                    collisions.append(match.start())
                    continue
                key = f"{name}/{encoding}"
                counts[key] = counts.get(key, 0) + 1
                if counts[key] <= 4:
                    hits.append({"rule": name, "encoding": encoding,
                                 "offset": base + stride * match.start()})

    record(binary, "ascii", 0, 1)
    for run in UTF16_RUN.finditer(binary):
        record(run.group()[::2], "utf-16le", run.start(), 2)
    return {"file": path.name, "bytes": len(binary), "sha256": hashlib.sha256(binary).hexdigest(),
            "counts": counts, "sample_offsets": hits,
            "compiler_panic_collisions": {"count": len(collisions), "sample_offsets": collisions[:4]}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--stage", choices=("input", "pre-sign", "signed-archive"), default="input")
    parser.add_argument("--archive", type=Path)
    parser.add_argument("files", nargs="+", type=Path)
    arguments = parser.parse_args()
    if (arguments.stage == "signed-archive") != (arguments.archive is not None):
        parser.error("signed-archive requires --archive, which applies only to that stage")
    records = [inspect(path) for path in arguments.files]
    report = {"format": "kvalah-binary-hygiene/1", "stage": arguments.stage,
              "status": "FAIL" if any(r["counts"] for r in records) else "PASS",
              "method": "full bytes, ASCII and UTF-16LE, no matched text logged",
              "files": records}
    if arguments.archive is not None:
        with arguments.archive.open("rb") as stream:
            report["archive"] = {"name": arguments.archive.name,
                                 "sha256": hashlib.file_digest(stream, "sha256").hexdigest()}
    text = json.dumps(report, indent=2) + "\n"
    if arguments.report:
        arguments.report.write_text(text, encoding="utf-8")
    else:
        print(text, end="")
    raise SystemExit(1 if report["status"] != "PASS" else 0)


if __name__ == "__main__":
    main()
