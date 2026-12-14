"""Synthetic fixtures exercising the NS oracle and rejection branches only."""
import argparse
from copy import deepcopy
import json
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import score_ns042 as score


class CorpusTests(unittest.TestCase):
    verifier = None

    def test_denominators_and_balanced_targets(self):
        cases = score.pairs()
        heldout = [case for case in cases if case["split"] == "test"]
        grid = score.Counter((x["answer"], x["intent"]) for x in heldout)
        self.assertEqual(len(grid), 16)
        self.assertEqual(set(grid.values()), {16})
        self.assertEqual(sum(c["claim"] == "Unknown" for c in heldout), 32)
        self.assertEqual(sum(c["claim"] == "Contradiction" for c in heldout), 32)
        actual = score.cohort_ns.ns_benchmark()
        self.assertEqual([x[-1] for x in actual], [x[-1] for x in score.cohort_data.benchmark()])

    def test_missing_and_conflicting_owners_are_distinct(self):
        missing = score.oracle("P needs Y. R needs Z. Who owns the dependency of P?")
        conflict = score.oracle("P needs Y. R needs Z. Y owner A. Y owner B. Who owns the dependency of P?")
        self.assertEqual(missing["claim"], "Unknown")
        self.assertEqual(conflict["claim"], "Contradiction")
        self.assertEqual(missing["answer"], conflict["answer"])
        with self.assertRaises(ValueError):
            score.oracle("P needs Y. R needs Z. Who owns P and R?")

    def test_model_proposals_do_not_supply_facts(self):
        if self.verifier is None:
            self.skipTest("supply the built ns_verify with --verifier")
        cases = score.pairs()
        heldout = [case for case in cases if case["split"] == "test"]
        # The four synthetic vectors exercise malformed, correctly routed,
        # constant and wrong-argument intents. These are not measurements.
        outputs = [[[0] for _ in range(864)] for _ in range(4)]
        for item in heldout:
            pos = item["intent_row"]-1152
            outputs[1][pos] = score.CODES[item["intent"]]
            outputs[2][pos] = score.CODES["C"]
            outputs[3][pos] = score.CODES[{"A": "B", "B": "A", "C": "X", "X": "C"}[item["intent"]]]
        score.verify(cases, self.verifier, outputs)
        self.assertEqual([sum(x["accepted"][i] is not None for x in heldout)
                          for i in range(4)], [0, 256, 64, 0])
        train = [json.loads(row) for row in score.training_rows(cases).splitlines()]
        self.assertEqual(train, score.cohort_ns.ns_benchmark()[:1152])
        bad = deepcopy(cases)
        bad[0]["proof"]["claim"] = {"Team": "forged"}
        with self.assertRaises(ValueError):
            score.training_rows(bad)
        bad = deepcopy(cases)
        bad[0]["intent_row"] = 1152
        with self.assertRaises(ValueError):
            score.training_rows(bad)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--verifier", required=True, type=Path)
    CorpusTests.verifier = parser.parse_args().verifier
    unittest.main(argv=[sys.argv[0]], verbosity=2)
