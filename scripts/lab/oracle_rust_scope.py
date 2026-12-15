"""Test-only compiler oracle for four fixed, in-memory Rust programs.

The markers delimit usage sites, not expected definitions. Replacing just
one read by a constant or identity must make exactly its binding unused.
No user workspace, build system, plugin, linker or produced binary is run.
"""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess
import tempfile

CASES = (
    "pub fn f(x:u32)->u32 { let x=#x#; let y=#x#; #y# }",
    "pub fn g(x:u32)->u32 { let c=|x:u32| #x#; #c#(#x#) }",
    "pub fn h(x:u32)->u32 { let c=|v:u32| #x#; #c#(#x#) }",
    "mod m { pub fn relay<T>(a:T)->T { #a# } } use crate::m::relay as r; "
    "pub fn f(x:u32)->u32 { #r#(#x#) }",
)
REPLACE = {"x": "0", "y": "0", "a": "loop {}", "c": "core::convert::identity",
           "r": "core::convert::identity"}


def unused(root, compiler, source):
    line = subprocess.run([compiler, "--crate-name", "fixture", "--edition=2024", "--crate-type=lib",
                           "--emit=metadata", "--error-format=json", "-W", "unused_variables",
                           "-W", "dead_code", "-o", "fixture.rmeta", "-"],
                          cwd=root, input=source.encode(), capture_output=True, timeout=15, check=True)
    diagnostics = [json.loads(x) for x in line.stderr.splitlines()]
    return {span["byte_start"] for d in diagnostics
            if (d.get("code") or {}).get("code") in ("unused_variables", "dead_code")
            for span in d["spans"] if span["is_primary"]}


def links(root, compiler, tagged):
    source = tagged.replace("#", "")
    sites = [(m.start()-2*i, m[1]) for i, m in enumerate(re.finditer("#([a-z])#", tagged))]
    unused(root, compiler, source)
    result = []
    for pos, symbol in sites:
        # Keep only this occurrence of a possibly shadowed scalar. Use one
        # byte for other occurrences so declaration offsets do not change.
        text = list(source)
        for idx, other in sites:
            if idx != pos and other == symbol:
                text[idx] = "0"
        kept = "".join(text)
        removed = kept[:pos] + REPLACE[symbol] + kept[pos+1:]
        before = unused(root, compiler, kept)
        after = unused(root, compiler, removed)
        candidates = [i for i in after-before if i < pos]
        if len(candidates) != 1:
            raise ValueError(f"unresolved compiler witness at {pos}: {candidates}")
        result.append([pos, candidates[0]])
    return source, result


def compare(root, compiler, probe):
    rows = []
    for i, fixture in enumerate(CASES):
        source, expected = links(root, compiler, fixture)
        path = root / f"case{i}.rs"
        path.write_bytes(source.encode())
        run = subprocess.run([probe, str(root)], input=(path.name+"\n").encode(),
                             capture_output=True, timeout=15, check=True)
        measured = json.loads(run.stdout)
        if measured.get("links") != expected or measured["references"] != len(expected):
            raise ValueError(f"binding mismatch in {i}: {expected}, {measured}")
        rows.append(dict(case=i, source_sha256=sha256(path.read_bytes()).hexdigest(),
                         rustc_witnesses=expected, observed=measured["links"]))
    version = subprocess.check_output([compiler, "--version"], timeout=15).decode().strip()
    return dict(compiler=version, scope="four complete synthetic Rust modules",
                verified_links=sum(len(row["observed"]) for row in rows), cases=rows)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--probe", type=Path, required=True)
    parser.add_argument("--temporary-root", type=Path, required=True)
    parser.add_argument("--rustc", default="rustc")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=args.temporary_root) as tmp:
        print(json.dumps(compare(Path(tmp).resolve(), args.rustc, args.probe.resolve(strict=True)), indent=2))
