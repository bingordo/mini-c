"""Freshness regressions for tools/test_cranelift.py without Cargo or a C compiler."""
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_cranelift as harness


class CraneliftHarnessFreshnessTests(unittest.TestCase):
    def test_stale_artifacts_cannot_satisfy_silent_backend_and_linker(self):
        self.assertTrue(harness.harness_self_test())


if __name__ == "__main__":
    unittest.main()
