"""Versioned identity of the coordinator's *semantic* encoding, separate from host identity."""
import hashlib
from importlib.metadata import PackageNotFoundError, version
import json
from pathlib import Path
import platform
import re
import sys

from .errors import SidecarError

FORMAT = "kvalah-tokenization/1"
PACKAGES = ("transformers", "tokenizers", "sentencepiece", "Jinja2", "mistral-common", "tiktoken")
ARTIFACTS = frozenset((
    "config.json", "params.json", "generation_config.json", "chat_template.jinja",
    "chat_template.json", "tokenizer_config.json", "tokenizer.json", "tokenizer.model",
    "special_tokens_map.json", "added_tokens.json", "vocab.json", "vocab.txt",
    "merges.txt", "sentencepiece.bpe.model", "spiece.model", "tekken.json",
    "processor_config.json", "preprocessor_config.json", "tokenizer.tiktoken",
))


def reject():
    raise SidecarError("TOKENIZER_MISMATCH", "The selected tokenizer does not match the sealed encoding contract")


def digest(value):
    # Fixed ASCII record keys, UTF-8, finite strings and integers only.
    encoded = json.dumps(value, sort_keys=True, allow_nan=False, ensure_ascii=False,
                         separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(encoded).hexdigest()


def artifacts(directory):
    root = Path(directory)
    files = {}
    for p in sorted(root.iterdir()):
        if p.name == "chat_templates":
            if p.is_symlink() or not p.is_dir() or getattr(p, "is_junction", lambda: False)():
                reject()
            candidates = list(p.iterdir())
        elif p.name in ARTIFACTS or p.name.startswith(("tokenizer.", "vocab.", "merges.")):
            candidates = [p]
        else:
            continue
        for item in candidates:
            if item.is_symlink() or not item.is_file() or len(files) >= 128:
                reject()
            name = item.relative_to(root).as_posix()
            if not name.isascii() or item.stat().st_size > 256 * 1024 * 1024:
                reject()
            with item.open("rb") as f:
                files[name] = hashlib.file_digest(f, "sha256").hexdigest()
    if not files.keys() & {"tokenizer.json", "tokenizer.model", "tekken.json", "spiece.model", "vocab.json", "vocab.txt"}:
        reject()
    return files


def packages():
    values = {}
    for name in PACKAGES:
        try:
            values[name] = version(name)
        except PackageNotFoundError:
            values[name] = None
    return values


SEMANTIC = "kvalah-tokenization/2"
# V2 covers only the two reviewed paths. In particular a tokenizer.json
# fast encoder must not silently construct a tokenizer from SentencePiece.
PINS = {"transformers": "5.24.1", "tokenizers": "0.23.3", "Jinja2": "3.1.6",
        "mistral-common": "1.13.1", "tiktoken": "0.14.0"}


def active_packages(backend, files, installed):
    if backend == "mistral_common" and "tekken.json" in files:
        names = ("transformers", "mistral-common", "tiktoken")
    elif backend == "transformers_fast" and "tokenizer.json" in files and not any(
            name.endswith(".model") or name == "tekken.json" for name in files):
        names = ("transformers", "tokenizers", "Jinja2")
    else:
        reject()
    if any(installed.get(k) != PINS[k] for k in names):
        reject()
    return {k: installed[k] for k in names}


def contract(identity, files, tok, options, legacy_hash, template_hash, maximum):
    if not isinstance(identity, dict) or not re.fullmatch("[a-f0-9]{40}", str(identity.get("revision", ""))) or not re.fullmatch("[a-f0-9]{64}", str(identity.get("files_digest", ""))):
        reject()
    if type(maximum) is not int or not 2 <= maximum <= 8192:
        reject()
    backend = options.get("backend", "transformers_fast")
    if identity.get("backend") != backend:
        reject()
    if "tekken.json" in files and backend != "mistral_common":
        reject()
    if backend != "mistral_common" and not getattr(tok, "is_fast", False):
        reject()
    versions = packages()
    if backend == "mistral_common" and not versions["mistral-common"]:
        reject()
    # Vocabulary and merges are embedded in Tekken / tokenizer.json or in the
    # standalone files enumerated above. Bind effective special IDs as well.
    specials = {k: getattr(tok, k, None) for k in ("bos_token_id", "eos_token_id", "unk_token_id", "pad_token_id")}
    config = {
        "version": FORMAT,
        "model": {"revision": identity["revision"], "files_digest": identity["files_digest"]},
        "artifacts": files, "tokenizer_hash": legacy_hash, "chat_template_hash": template_hash,
        "backend": backend, "implementation": type(tok).__module__ + "." + type(tok).__qualname__,
        "options": options, "special_ids": specials,
        "python": {"implementation": sys.implementation.name, "api": list(sys.version_info[:2])},
        "packages": versions, "max_length": maximum,
        "text": "preserve-unicode-scalar-sequence", "normalizer": "pinned-tokenizer-only",
        "bos_eos": "template-only", "truncation": "reject-entire-row",
        "attention": "causal-unpadded", "mask": "verified-assistant-prefix-v1",
    }
    requested = identity.get("version", FORMAT)
    if requested == SEMANTIC:
        config["version"] = SEMANTIC
        config["packages"] = active_packages(backend, files, versions)
        del config["python"]
    elif requested != FORMAT:
        reject()
    value = digest(config)
    if identity.get("expected_sha256", value) != value:
        reject()
    return {"tokenizer_contract": config, "tokenizer_contract_sha256": value,
            "tokenizer_runtime": {"implementation": sys.implementation.name, "python": platform.python_version(), "os": sys.platform,
                                  "machine": platform.machine(), "packages": versions}}
