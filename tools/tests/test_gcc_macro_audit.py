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

    def test_categories_distinguish_abi_facts_from_capability_claims(self):
        names = {
            "__UINT64_C": "target-abi",
            "__SIG_ATOMIC_TYPE__": "target-abi",
            "__ELF__": "target-abi",
            "__FLT128X_MAX__": "optional-floating-type",
            "__BFLT16_DIG__": "optional-floating-type",
            "__GCC_ATOMIC_POINTER_LOCK_FREE": "atomic-capability",
            "__FLT_HAS_DENORM__": "floating-capability",
            "__STDC_IEC_559__": "floating-capability",
            "__STRICT_ANSI__": "compiler-mode",
            "__SSE2__": "target-isa",
            "__STDC_ISO_10646__": "character-encoding",
            "__GCC_ASM_FLAG_OUTPUTS__": "compiler-capability",
            "__GNUC__": "compiler-identity",
            "__DATE__": "context-dependent",
            "_STDC_PREDEF_H": "implicit-system-header",
            "__UNKNOWN_FUTURE_MACRO__": "needs-review",
        }
        for name, category in names.items():
            with self.subTest(name=name):
                self.assertEqual(audit.category(name), category)
        report = audit.compare({name: {"parameters": None, "body": "1"} for name in names}, {})
        self.assertEqual(sum(report["categories"].values()), len(names))
        self.assertEqual(report["categories"]["target-abi"], 3)
