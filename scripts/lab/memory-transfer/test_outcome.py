from pathlib import Path
import json
import runpy
import tempfile
import unittest
from unittest.mock import patch


api = runpy.run_path(str(Path(__file__).with_name("outcome.py")))
classify = api["classify"]
legacy_codes = api["legacy_codes"]
publish = api["publish"]


def facts(**changes):
    return {
        "schema": 2, "attempt": "trial-14", "head": "a" * 40, "profile_digest": "b" * 64,
        "generation": 8, "phase": "finished", "expected": "delivered",
        "expected_reason": None, "reason": None, "runner_started": True, "runner_exit": 0,
        "native_exit": 0, "stop_requested": False, "stop_exit": None,
        "timestamps_ns": dict.fromkeys(("runner_start", "stop_requested", "stop_ack", "quiescent", "release")),
        "answers": 128, "expected_answers": 128, "terminal_verified": True,
        "artifact_present": True, "artifact_verified": True, "receipts_verified": True,
        "quiescent": True, "budget_settled": True, "released": True, **changes,
    }


class OutcomeTests(unittest.TestCase):
    def test_delivery_needs_verified_terminal_and_answers(self):
        self.assertEqual(classify(facts())["test_verdict"], "PASS")
        for change in ({"terminal_verified": None}, {"answers": 127}, {"artifact_verified": None}):
            self.assertEqual(classify(facts(**change))["test_verdict"], "INCONCLUSIVE")

    def test_successful_stop_does_not_deliver_failed_work(self):
        record = facts(terminal_verified=False, artifact_present=False, artifact_verified=False,
                       runner_exit=1, native_exit=1, stop_requested=True, stop_exit=0,
                       answers=34, reason="no-replica")
        self.assertEqual(classify(record)["work_outcome"], "failed")
        self.assertEqual(classify(record)["test_verdict"], "FAIL")
        record.update(expected="failed", expected_reason="no-replica")
        self.assertEqual(classify(record)["test_verdict"], "PASS")
        record["reason"] = "tls-setup"
        self.assertEqual(classify(record)["test_verdict"], "FAIL")

    def test_successful_work_can_have_failed_cleanup(self):
        r = classify(facts(runner_exit=1, stop_requested=True, stop_exit=1))
        self.assertEqual((r["work_outcome"], r["cleanup_outcome"], r["test_verdict"]),
                         ("delivered", "failed", "FAIL"))

    def test_failure_before_spawn_preserves_zero_consumption(self):
        r = classify(facts(generation=None, phase="admission-refused", expected="refused",
                           expected_reason="denied", reason="denied", runner_started=False,
                           runner_exit=None, native_exit=None, terminal_verified=False, answers=0,
                           artifact_present=False, artifact_verified=False))
        self.assertEqual((r["work_outcome"], r["test_verdict"]), ("refused", "PASS"))

    def test_stopped_reply_is_distinct_from_reconcile(self):
        r = facts(expected="stopped", expected_reason="cancelled", reason="cancelled", runner_exit=1,
                  stop_requested=True, stop_exit=0, native_exit=1, terminal_verified=False,
                  artifact_present=False, artifact_verified=False, answers=0)
        r["timestamps_ns"].update(stop_requested=101, stop_ack=110, quiescent=500, release=600)
        self.assertEqual(classify(r)["stop_ack_ns"], 9)
        self.assertEqual(classify(r)["test_verdict"], "PASS")
        r.update(quiescent=None, budget_settled=None, released=None)
        self.assertEqual(classify(r)["test_verdict"], "INCONCLUSIVE")

    def test_signatures_cannot_be_substituted_by_exit_codes(self):
        self.assertEqual(classify(facts(receipts_verified=False))["test_verdict"], "INCONCLUSIVE")
        with self.assertRaisesRegex(ValueError, "schema"):
            classify({"schema": 2, "runner_exit": 0})
        with self.assertRaisesRegex(ValueError, "unbound terminal"):
            classify(facts(generation=None))

    def test_legacy_status_requires_producer_binding(self):
        old = {"status": 0, "terminal": False}
        frame = {"state": "reconcile", "exit": 1}
        self.assertEqual(legacy_codes(old, frame, "cycle-stop")["native_exit"], 1)
        self.assertEqual(legacy_codes(old, frame, "cycle-stop")["stop_exit"], 0)
        self.assertIsNone(legacy_codes(old, frame, "cycle-stop")["runner_exit"])
        self.assertIsNone(legacy_codes(old, frame, "unknown")["stop_exit"])

    def test_repeated_publication_preserves_original(self):
        with tempfile.TemporaryDirectory() as directory:
            p = Path(directory) / "attempt.json"
            original = publish(facts(), p)
            with self.assertRaises(FileExistsError):
                publish(facts(), p)
            self.assertEqual(json.loads(p.read_bytes()), original)
            self.assertEqual(list(p.parent.iterdir()), [p])

    def test_failed_publication_preserves_facts_and_storage(self):
        with tempfile.TemporaryDirectory() as directory:
            p = Path(directory) / "attempt.json"
            record = facts(reason="cleanup-denied")
            operation = "rename" if api["os"].name == "nt" else "link"
            with patch.object(api["os"], operation, side_effect=OSError("write failed")):
                with self.assertRaisesRegex(OSError, "write failed"):
                    publish(record, p)
            self.assertEqual(record["reason"], "cleanup-denied")
            self.assertEqual(list(p.parent.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
