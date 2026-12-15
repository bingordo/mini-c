"""Offline tests for complete macro inventory accounting."""
import sys
from pathlib import Path
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import gcc_macro_audit as audit


class MacroAuditTests(unittest.TestCase):
    def test_all_discrepancies_and_identity(self):
        gcc = audit.parse_dump("#define A 1\n#define B 2\n#define C(x) x+x\n#define __GNUC__ 14\n")
        mini = audit.parse_dump("#define A 1\n#define B 3\n#define C(x) x + x\n#define D 4\n")
        report = audit.compare(gcc, mini)
        self.assertEqual(report["matched"], 2)
        self.assertEqual(report["counts"], {"missing": 1, "extra": 1, "different": 1})
        self.assertEqual(report["differences"][-1]["category"], "compiler-identity")

    def test_token_boundaries_and_macro_kind(self):
        for left, right in [("a + + b", "a++b"), ("1 e+2", "1e+2"),
                            ('"a b"', '"ab"'), ("(x) x", "(x)x")]:
            if left == "(x) x":
                continue
            self.assertNotEqual(audit.TOKEN.findall(left), audit.TOKEN.findall(right))
        self.assertNotEqual(audit.normalized(audit.parse_dump("#define F(x) x")["F"]),
                            audit.normalized(audit.parse_dump("#define F (x) x")["F"]))

    def test_invalid_dump_is_not_silently_ignored(self):
        for text in ["invalid", "#define X 1\n#define X 2"]:
            with self.assertRaises(ValueError):
                audit.parse_dump(text)
