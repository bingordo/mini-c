"""Unit coverage for MCPP baseline classification."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from mcpp_baseline import category, classify, diagnostic_present, gate_failures
from mcpp_pp_tokens import normalize


class MCppBaselineTests(unittest.TestCase):
    def test_inventory(self):
        for name, expected in [
            ("n_1.t", "positive"), ("i_1.t", "positive"),
            ("e_1.t", "negative"), ("n_8.t", "negative"), ("n_cplus.t", "c++"),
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

    def test_gcc_utf8_profile(self):
        for statuses, tokens, expected in [
            ([0, 1, 0], [b"a", None, b"a"], "matching-gcc-utf8-profile"),
            ([0, 0, 0], [b"a", b"b", b"a"], "matching-gcc-utf8-profile"),
            ([0, 1, 0], [b"a", None, b"b"], "token-mismatch"),
            ([0, 1, 1], [b"a", None, None], "internal-rejection"),
            ([1, 1, 0], [None, None, b"a"], "reference-inconclusive"),
            ([0, 2, 0], [b"a", None, b"a"], "execution-failure"),
            ([0, 0, 0], [b"a", None, b"a"], "normalization-failure"),
        ]:
            self.assertEqual(classify("positive", statuses, tokens, [], True), expected)

    def test_pp_tokens(self):
        self.assertEqual(normalize(rb'12E+EXP .2e-EXP 12p+A \ ^ ?? %:%:'),
                         ["12E+EXP", ".2e-EXP", "12p+A", "\\", "^", "?", "?", "##"])
        self.assertEqual(normalize(b"x++ + y <::> ... 1+2"),
                         ["x", "++", "+", "y", "[", "]", "...", "1", "+", "2"])
        self.assertNotEqual(normalize(b"++"), normalize(b"+ +"))
        self.assertNotEqual(normalize(b"12p+A"), normalize(b"12p + A"))
        self.assertEqual(normalize(rb"int abc1\u5B57;"),
                         normalize("int abc1字;".encode()))
        self.assertEqual(normalize(rb"abc\U00005b57"), normalize(rb"abc\u5B57"))
        self.assertNotEqual(normalize(rb'"\u5B57"'), normalize('"字"'.encode()))
        self.assertEqual(normalize(b'L"a b" L \'x\' '),
                         ['L"a b"', "L", "'x'"])
        with self.assertRaises(ValueError):
            normalize(b'"unclosed')

    def test_line_markers_and_pragma_policy(self):
        source = b'# 23 "file.c" 1 3 4\n#pragma who knows ?\n#pragma pack(1)\nfoo'
        self.assertEqual(normalize(source, ("who",)),
                         ["#", "pragma", "pack", "(", "1", ")", "foo"])
        self.assertIn("who", normalize(source))
        self.assertEqual(normalize(b'# 23 + 5\n'), ["#", "23", "+", "5"])

    def test_named_gate(self):
        expected = {"n_1.t": {"status": "matching-tokens"},
                    "e_1.t": {"status": "matching-rejection", "diagnostic": "bad macro"}}
        rows = [{"case": "n_1.t", "status": "matching-tokens"},
                {"case": "e_1.t", "status": "matching-rejection",
                 "expected_diagnostic_present": True}]
        self.assertEqual(gate_failures(rows, expected), [])
        self.assertTrue(gate_failures(rows[1:], expected))
        rows[0]["status"] = "reference-disagreement"
        self.assertTrue(gate_failures(rows, expected))
        rows[0]["status"] = "matching-tokens"
        rows[1]["expected_diagnostic_present"] = False
        self.assertTrue(gate_failures(rows, expected))
        self.assertTrue(diagnostic_present(b"x.c:4:3: error[E0001]: bad macro", "bad macro"))
        self.assertFalse(diagnostic_present(b"x.c:4:3: warning: bad macro", "bad macro"))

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
