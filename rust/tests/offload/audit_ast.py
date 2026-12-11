"""Measure parse coverage and graph effects using the unmodified MCP contracts."""
from collections import Counter

from protocol import file_sha256


def outline_evidence(client, path):
    reply = client.tool("kvalah_compute", {"op": "outline", "path": path})
    value = reply["structuredContent"]
    error = value.get("error", {}).get("code") or value.get("skipped")
    if reply.get("isError") or error:
        assert error, path
        return {"admitted": False, "status": "skipped", "reason": error,
                "symbols": 0, "imports": 0, "exports": 0, "named_specifiers": 0}

    issues = (value.get("parseErrors", 0) or value.get("parseError") or value.get("approximate")
              or value.get("truncated") or value.get("withheld") or value.get("supported") is False)
    full = not issues
    if "complete" in value:
        assert value["complete"] == full, (path, value["complete"])
    imports = value["imports"]
    return {
        "admitted": True, "status": "parsed" if full else "partial",
        "precision": value.get("precision", "approximate" if value.get("approximate") else "syntactic"),
        "parse_errors": value.get("parseErrors", 0),
        "parse_error": value.get("parseError"),
        "truncated": value.get("truncated", False),
        "truncation_reasons": value.get("truncationReasons", []),
        "withheld": value.get("withheld", 0),
        "diagnostics": value.get("diagnostics", []),
        "symbols": len(value["symbols"]), "imports": len(imports), "exports": len(value["exports"]),
        "named_specifiers": sum(len(item["names"]) for item in imports),
        "import_clauses": [
            {"line": item["line"], "kind": item["kind"], "source": item["source"], "specifiers": len(item["names"])}
            for item in imports
        ],
    }


def summarize_outlines(rows):
    states = Counter(row["status"] for row in rows)
    totals = {key: sum(row.get(key, 0) for row in rows)
              for key in ("symbols", "imports", "exports", "named_specifiers", "parse_errors")}
    return {**totals, "parsed": states["parsed"], "partial": states["partial"],
            "skipped": states["skipped"], "admitted": len(rows) - states["skipped"],
            "total": len(rows), "parsed_fraction": round(states["parsed"] / len(rows), 6)}


def corpus_audit(clients, root, paths):
    rows = {}
    for name in paths:
        file = root / name
        rows[name] = {
            "sha256": file_sha256(file), "bytes": file.stat().st_size,
            **{impl: outline_evidence(client, name) for impl, client in clients.items()},
        }

    summary, graphs = {}, {}
    for impl, client in clients.items():
        result = client.operation(op="deps", full=True)
        graph = result["graph"]
        assert result["files"] == len(graph) and result["edges"] == sum(map(len, graph.values()))
        reverse = {source: [] for source in graph}
        for source, targets in graph.items():
            for target in targets:
                reverse[target].append(source)
        for name, row in rows.items():
            row[impl].update({
                "graph_indexed": name in graph, "resolved_dependencies": sorted(graph.get(name, [])),
                "resolved_importers": sorted(reverse.get(name, [])),
            })
        summary[impl] = summarize_outlines([row[impl] for row in rows.values()])
        graphs[impl] = {key: result[key] for key in (
            "files", "edges", "cycles", "complete", "incomplete", "scannedBytes", "unresolved"
        )}
    return {"files": rows, "coverage": summary, "graphs": graphs}


def matched_subset(audit, source, target):
    names = [name for name, row in audit["files"].items()
             if row["rust"]["status"] == row["node"]["status"] == "parsed"]
    for name in names:
        file = target / name
        file.parent.mkdir(parents=True, exist_ok=True)
        data = (source / name).read_bytes()
        file.write_bytes(data)
        assert file_sha256(file) == audit["files"][name]["sha256"]
    return names
