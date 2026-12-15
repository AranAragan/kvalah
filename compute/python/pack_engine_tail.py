"""Create the pinned, native BF16 subset. No downloads or arbitrary tensor formats."""
import hashlib
import json
import os
from pathlib import Path
import struct
import sys

FULL = "fdf756fa7fcbe7404d5c60e26bff1a0c8b8aa1f72ced49e7dd0210fe288fb7fe"


def unique(x):
    if len(x) != len(dict(x)):
        raise ValueError("duplicate header")
    return dict(x)


def require(ok):
    if not ok:
        raise ValueError("Qwen source mismatch")


def subset(src, dst):
    require(not src.is_symlink() and not dst.is_symlink() and dst.is_dir())
    with src.open("rb") as f:
        require(hashlib.file_digest(f, "sha256").hexdigest() == FULL)
        f.seek(0)
        size, = struct.unpack("<Q", f.read(8))
        require(size == 32280)
        fields = json.loads(f.read(size), object_pairs_hook=unique)
        result = {"__metadata__": {"source": FULL, "format": "pt", "cut": "20"}}
        spans = []
        n = 0
        for name, info in sorted(fields.items()):
            if not (name in {"model.embed_tokens.weight", "model.norm.weight"} or
                    name.startswith(tuple(f"model.layers.{i}." for i in range(20, 24)))):
                continue
            a, b = info["data_offsets"]
            require(info["dtype"] == "BF16" and 0 <= a < b <= 988065536)
            result[name] = dict(info, data_offsets=[n, n+b-a])
            spans.append((name, size+8+a, b-a))
            n += b-a
        require(len(spans) == 50 and n == 391570176)
        h = json.dumps(result, sort_keys=True, separators=(",", ":")).encode()
        h += b" "*(-len(h) % 8)
        tmp = dst / "tail.part"
        hashes = {}
        with tmp.open("xb") as out:
            out.write(struct.pack("<Q", len(h))+h)
            for name, offset, length in spans:
                f.seek(offset)
                digest = hashlib.sha256()
                while length:
                    block = f.read(min(length, 1 << 20))
                    require(bool(block))
                    out.write(block)
                    digest.update(block)
                    length -= len(block)
                hashes[name] = digest.hexdigest()
            out.flush()
            os.fsync(out.fileno())
        f.seek(0)
        require(hashlib.file_digest(f, "sha256").hexdigest() == FULL)
    with tmp.open("rb") as handle:
        pin = hashlib.file_digest(handle, "sha256").hexdigest()
    with (dst/"manifest.json").open("x", encoding="utf-8", newline="\n") as file:
        json.dump(dict(schema=1, source=FULL, cut=20, sha256=pin, tensors=result, checksums=hashes),
                  file, sort_keys=True, separators=(",", ":"))
    require(not (dst/"tail.safetensors").exists())
    tmp.rename(dst/"tail.safetensors")
    print(len(h), n, pin)


if __name__ == "__main__":
    subset(Path(sys.argv[1]), Path(sys.argv[2]))
