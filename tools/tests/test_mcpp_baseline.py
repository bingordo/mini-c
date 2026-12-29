"""Unit coverage for MCPP baseline classification."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from mcpp_baseline import category, classify


class MCppBaselineTests(unittest.TestCase):
    def test_inventory(self):
        for name, expected in [
            ("n_1.t", "positive"), ("i_1.t", "positive"),
            ("e_1.t", "negative"), ("n_cplus.t", "c++"),
            ("n_post99.t", "quality-or-extension"), ("test.h", "support-header"),
        ]:
            self.assertEqual(category(Path(name)), expected)

    def test_positive(self):
        self.assertEqual(classify("positive", [0, 0, 0], [b"a"] * 3, []),
                         "matching-tokens")
        self.assertEqual(classify("positive", [0, 0, 0], [b"a", b"a", b"b"], []),
                         "token-mismatch")
        self.assertEqual(classify("positive", [0, 0, 0], [b"a", b"b", b"a"], []),
                         "reference-disagreement")
        self.assertEqual(classify("positive", [0, 0, 0], [b"a", b"a", None], []),
                         "normalization-failure")

    def test_rejection(self):
        self.assertEqual(classify("negative", [1, 1, 0], [], [True] * 3),
                         "missing-diagnostic")
        self.assertEqual(classify("negative", [1, 1, 1], [], [True] * 3),
                         "matching-rejection")
        self.assertEqual(classify("negative", [1, 1, "timeout"], [], []),
                         "execution-failure")
        self.assertEqual(classify("negative", [1, 0, 1], [], []),
                         "reference-inconclusive")


if __name__ == "__main__":
    unittest.main()
