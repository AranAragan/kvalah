import unittest
from collections import Counter

from economy_plan import ARMS, protocol, check_receipts, sha


class PlanTests(unittest.TestCase):
    def test_orders_and_integrity(self):
        rows = protocol(sha("test"))
        self.assertEqual(len({p["task"] for p in rows}), 10)
        pairs = Counter()
        for p in rows:
            self.assertEqual(sorted(p["order"]), list(ARMS))
            self.assertEqual(p["snapshot"], sha(p["text"]))
            pairs.update(zip(p["order"], p["order"][1:]))
        self.assertEqual(len(pairs), 20)
        self.assertEqual(set(pairs.values()), {2})
        for i in range(5):
            self.assertEqual(set(Counter(p["order"][i] for p in rows).values()), {2})

    def test_cannot_score_without_receipts(self):
        with self.assertRaises(ValueError):
            check_receipts(sha("test"), [])
        plan = protocol(sha("test"))
        rows = [dict(p, arm=arm, kind="synthetic") for p in plan for arm in p["order"]]
        with self.assertRaisesRegex(ValueError, "provider usage"):
            check_receipts(sha("test"), rows)
        rows[0].update(kind="usage", quality="correct", answerSha=sha("wrong"))
        with self.assertRaisesRegex(ValueError, "wrong answer"):
            check_receipts(sha("test"), rows)


if __name__ == "__main__":
    unittest.main()
