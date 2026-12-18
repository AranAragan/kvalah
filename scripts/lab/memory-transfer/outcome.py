"""Versioned physical MT01 attempt outcomes and legacy decoding."""

import json
import os
from pathlib import Path
import re
import sys
import tempfile


PROOFS = (
    "terminal_verified", "artifact_present", "artifact_verified", "receipts_verified",
    "quiescent", "budget_settled", "released",
)
TIMES = ("runner_start", "stop_requested", "stop_ack", "quiescent", "release")
EXPECTED = {"delivered", "failed", "refused", "stopped"}
FIELDS = {
    "schema", "attempt", "head", "profile_digest", "generation", "phase",
    "expected", "expected_reason", "reason", "runner_started", "runner_exit",
    "native_exit", "stop_requested", "stop_exit", "timestamps_ns", "answers",
    "expected_answers", *PROOFS,
}


def require(ok, label):
    if not ok:
        raise ValueError(f"attempt evidence: {label}")


def counter(value):
    return type(value) is int and value >= 0


def validate(facts):
    require(type(facts) is dict and set(facts) == FIELDS and facts["schema"] == 2, "schema")
    for key, pattern in (
        ("attempt", r"[a-z0-9][a-z0-9-]{0,62}"),
        ("head", r"[a-f0-9]{40}"),
        ("profile_digest", r"[a-f0-9]{64}"),
        ("phase", r"[a-z][a-z0-9-]{0,63}"),
    ):
        require(isinstance(facts[key], str) and re.fullmatch(pattern, facts[key]), key)
    require(facts["expected"] in EXPECTED, "expected outcome")
    for key in ("reason", "expected_reason"):
        value = facts[key]
        require(value is None or isinstance(value, str) and re.fullmatch(r"[a-z][a-z0-9-]{0,63}", value), key)
    require(facts["expected"] == "delivered" or facts["expected_reason"] is not None, "expected reason")
    generation = facts["generation"]
    require(generation is None or counter(generation) and generation > 0, "generation")
    for key in (*PROOFS, "runner_started"):
        require(facts[key] is None or type(facts[key]) is bool, key)
    require(type(facts["stop_requested"]) is bool, "stop requested")
    for key in ("runner_exit", "native_exit", "stop_exit"):
        require(facts[key] is None or type(facts[key]) is int, key)
    times = facts["timestamps_ns"]
    require(type(times) is dict and set(times) == set(TIMES), "timestamps")
    for key in TIMES:
        require(times[key] is None or counter(times[key]), key)
    for start, end in (("stop_requested", "stop_ack"), ("quiescent", "release")):
        if times[start] is not None and times[end] is not None:
            require(times[start] <= times[end], end)
    if not facts["stop_requested"]:
        require(facts["stop_exit"] is None and times["stop_requested"] is None and times["stop_ack"] is None, "unsent Stop")
    if facts["runner_started"] is False:
        require(facts["runner_exit"] is None and facts["native_exit"] is None and times["runner_start"] is None, "runner never started")
    if facts["artifact_verified"] is True:
        require(facts["artifact_present"] is True, "verified artifact missing")
    if facts["terminal_verified"] is True:
        require(generation is not None and facts["runner_started"] is True, "unbound terminal")
    if facts["released"] is True and generation is not None:
        require(facts["quiescent"] is True and facts["budget_settled"] is True, "release proof")
    answers, expected = facts["answers"], facts["expected_answers"]
    require(counter(expected) and 0 < expected <= 512, "expected answers")
    require(answers is None or counter(answers) and answers <= expected, "answer count")


def classify(facts):
    """Derive delivery, cleanup and verdict from separate observations."""
    validate(facts)
    finished = (
        facts["terminal_verified"] is True
        and facts["artifact_verified"] is True
        and facts["receipts_verified"] is True
        and facts["native_exit"] == 0
        and facts["answers"] == facts["expected_answers"]
    )
    absent = facts["terminal_verified"] is False and facts["artifact_present"] is False
    if finished:
        observed = "delivered"
    elif absent and facts["phase"] == "admission-refused" and facts["generation"] is None:
        observed = "refused"
    elif absent and facts["reason"] == "cancelled" and facts["stop_requested"]:
        observed = "stopped"
    elif absent and (
        facts["runner_exit"] not in (0, None) or facts["native_exit"] not in (0, None)
    ):
        observed = "failed"
    else:
        observed = "unknown"

    cleanup = tuple(facts[name] for name in ("quiescent", "budget_settled", "released"))
    stop_exit = facts["stop_exit"]
    if False in cleanup or stop_exit not in (0, None):
        cleanup_state = "failed"
    elif None in cleanup:
        cleanup_state = "unconfirmed"
    else:
        cleanup_state = "confirmed"

    if cleanup_state == "failed":
        verdict = "FAIL"
    elif observed == "unknown":
        verdict = "INCONCLUSIVE"
    elif observed != facts["expected"] or (
        facts["expected_reason"] is not None and facts["reason"] != facts["expected_reason"]
    ):
        verdict = "FAIL"
    elif cleanup_state != "confirmed" or facts["receipts_verified"] is not True:
        verdict = "INCONCLUSIVE"
    elif observed == "delivered" and facts["runner_exit"] != 0:
        verdict = "FAIL"
    else:
        verdict = "PASS"
    start, reply = (facts["timestamps_ns"][name] for name in ("stop_requested", "stop_ack"))
    return {
        "facts": facts,
        "work_outcome": observed,
        "cleanup_outcome": cleanup_state,
        "stop_ack_ns": None if start is None or reply is None else reply - start,
        "test_verdict": verdict,
    }


def legacy_codes(ended, last_frame, status_origin):
    """Decode only documented historical producer variants."""
    require(status_origin in ("cycle-stop", "observer-runner", "unknown"), "legacy producer")
    status = ended.get("status")
    state = last_frame.get("state")
    native = last_frame.get("status" if state == "closed" else "exit") if state in ("closed", "reconcile") else None
    return {
        "schema": 1,
        "runner_exit": status if status_origin == "observer-runner" else None,
        "stop_exit": status if status_origin == "cycle-stop" else None,
        "native_exit": native,
        "terminal_marker": ended.get("terminal"),
        "status_origin": status_origin,
    }


def publish(facts, path):
    """Create one immutable record after the caller has collected all proofs."""
    record = classify(facts)
    payload = (json.dumps(record, sort_keys=True, indent=2, allow_nan=False) + "\n").encode()
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as file:
            temporary = Path(file.name)
            file.write(payload)
            file.flush()
            os.fsync(file.fileno())
        if os.name == "nt":
            # Windows rename fails when the destination exists.
            os.rename(temporary, path)
        else:
            os.link(temporary, path)
    except BaseException as error:
        if temporary is not None:
            try:
                temporary.unlink(missing_ok=True)
            except OSError as cleanup:
                error.add_note(f"temporary outcome cleanup: {cleanup}")
        raise
    else:
        temporary.unlink(missing_ok=True)
    return record


def read(path):
    return json.loads(Path(path).read_text(encoding="utf-8-sig"))


def main(args):
    match args:
        case ["create", source, output]:
            publish(read(source), Path(output))
        case ["verify", path]:
            record = read(path)
            require(record == classify(record["facts"]), "changed verdict")
        case _:
            raise SystemExit("use outcome.py create FACTS OUTPUT or outcome.py verify RECORD")


if __name__ == "__main__":
    main(sys.argv[1:])
