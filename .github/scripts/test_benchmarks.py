"""Exercise CI timing collection and the existing 50% regression threshold."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from collect_benchmarks import mean_ms


class BenchmarkChecks(unittest.TestCase):
    def test_units_and_ansi(self):
        for mean, expected in [("20.0\u00b5s", 0.02), ("20us", 0.02), ("2.1ms", 2.1), ("2.066s", 2066)]:
            with self.subTest(mean=mean):
                row = f"  \x1b[1mTotal   1.0\u00b5s  {mean}  1ms  2.3s  0ms\x1b[0m"
                self.assertAlmostEqual(mean_ms(row), expected)

    def test_invalid_measurements(self):
        row = "Total 1ms 2ms 2ms 3ms 1ms"
        for text in ("", row + "\n" + row, "Total 1ms", row.replace("2ms", "0ms"),
                     row.replace("2ms", "nan"), row.replace("2ms", "3days")):
            with self.subTest(text=text), self.assertRaises(ValueError):
                mean_ms(text)

    def test_comparison_exit_status(self):
        script = Path(__file__).with_name("compare_benchmarks.py")
        with tempfile.TemporaryDirectory() as tmp:
            base, current = Path(tmp) / "previous.json", Path(tmp) / "new.json"
            base.write_text('{"benchmarks":[{"name":"fib","mean_ms":100}]}')
            for expected, entries in [
                (0, [("fib", 150)]), (1, [("fib", 151)]),
                (2, []), (2, [("other", 42)]), (2, [("fib", 0)]),
                (2, [("fib", 22), ("fib", 25)]), (2, [("fib", True)]),
            ]:
                with self.subTest(entries=entries):
                    rows = [{"name": k, "mean_ms": v} for k, v in entries]
                    current.write_text(json.dumps({"benchmarks": rows}))
                    run = subprocess.run([sys.executable, script, base, current],
                                         capture_output=True, text=True)
                    self.assertEqual(run.returncode, expected, run.stdout + run.stderr)


if __name__ == "__main__":
    unittest.main()
