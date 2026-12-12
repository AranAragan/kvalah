import copy
import unittest

from paired_usage import INPUT, measure


def fixture(arm):
    parts = dict.fromkeys(INPUT, 0)
    variant = arm == "variant"
    parts.update({"arguments": 6, "response": 7} if variant else {"source": 35})
    parts.update(schema=3, retry=2, verification=1, other=4)
    return dict(pair="toy1", arm=arm, kind="synthetic", snapshot="a"*64,
                task="b"*64, configuration="c"*64, order="BA", quality="correct",
                turns=[dict(receipt=("1" if variant else "0")*64, breakdown=parts,
                            input=sum(parts.values()), cached=5, output=10)],
                wallMs=60, local=dict(calls=0, input=0, output=0))


class Accounting(unittest.TestCase):
    def test_counterfactual(self):
        a, b = fixture("baseline"), fixture("variant")
        result = measure([a, b])
        self.assertEqual(result["status"], "SYNTHETIC")
        delta = result["results"][0]["baselineMinusVariant"]
        self.assertEqual((delta["input"], delta["uncached"], delta["output"]), (22, 22, 0))
        self.assertEqual(measure([])["status"], "NOT_MEASURED")
        for rows in ([a], [a, b, b], [a, dict(b, snapshot="d"*64)], [a, dict(b, kind="usage")]):
            with self.assertRaises(ValueError):
                measure(rows)
        for patch in (dict(cached=24), dict(input=3), dict(output=-1),
                      dict(receipt="0"*64), dict(output=True)):
            other = copy.deepcopy(b)
            other["turns"][0].update(patch)
            with self.assertRaises(ValueError):
                measure([a, other])


if __name__ == "__main__":
    unittest.main()
