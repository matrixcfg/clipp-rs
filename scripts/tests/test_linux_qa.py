"""Check the Linux QA entry points without starting a desktop session."""

import os
from pathlib import Path
import subprocess
import sys
import unittest


class LinuxQA(unittest.TestCase):
    def test_optimized_python_refuses_to_run(self):
        qa = Path(__file__).resolve().parents[1] / "qa"
        for script in ("linux.py", "wayland.py"):
            with self.subTest(script=script):
                result = subprocess.run(
                    [sys.executable, "-B", qa / script],
                    env={**os.environ, "PYTHONOPTIMIZE": "1", "CLIPP_SCOPE": "qa-guard"},
                    capture_output=True, text=True, timeout=5,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("requires assertions", result.stderr)


if __name__ == "__main__":
    unittest.main()
