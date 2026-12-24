"""Cases for the benchmark report: units, shared measures and bad results."""

import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest

import bmf

COUNTS = {"ops": 20, "payload_bytes": 1000, "calls": 2, "bytes_read": 1600, "bytes_written": 500}


class Report(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.dir = Path(directory.name)
        self.output = self.dir / "bmf.json"

    def criterion(self, name, median, lower, upper, counts=None):
        results = self.dir / "criterion" / name / "new"
        results.mkdir(parents=True)
        interval = {"lower_bound": lower, "upper_bound": upper}
        estimates = {"median": {"point_estimate": median, "confidence_interval": interval}}
        (results / "benchmark.json").write_text(json.dumps({"full_id": name}))
        (results / "estimates.json").write_text(json.dumps(estimates))
        if counts is not None:
            (results / "storage.json").write_text(json.dumps(counts))
        return self.dir / "criterion"

    def pytest(self, name, median, q1, q3, counts):
        path = self.dir / "pytest.json"
        stats = {"median": median, "q1": q1, "q3": q3}
        results = [{"name": name, "stats": stats, "extra_info": counts}]
        path.write_text(json.dumps({"benchmarks": results}))
        return path

    def run_main(self, *args):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            status = bmf.main([*map(str, args), "--output", str(self.output)])
        return status, out.getvalue(), err.getvalue()

    def test_both_sources_give_the_same_measures_per_operation(self):
        home = self.criterion("rust/read/random", 4000.0, 2000.0, 8000.0, COUNTS)
        path = self.pytest("python/read/random", 4e-6, 2e-6, 8e-6, COUNTS)
        status, out, err = self.run_main("--criterion", home, "--pytest", path)
        self.assertEqual((status, err), (0, ""))
        report = json.loads(self.output.read_text())
        self.assertEqual(list(report), ["python/read", "rust/read"])
        for [variant] in report.values():
            self.assertEqual(variant["parameters"], {"shape": "random"})
            values = variant["measures"]
            self.assertEqual(tuple(values), bmf.MEASURES)
            for measure, value, lower, upper in (
                ("latency", 200, 100, 400),
                ("throughput", 5e6, 2.5e6, 1e7),
            ):
                self.assertAlmostEqual(values[measure]["value"], value)
                self.assertAlmostEqual(values[measure]["lower_value"], lower)
                self.assertAlmostEqual(values[measure]["upper_value"], upper)
            self.assertEqual(values["calls-per-op"], {"value": 0.1})
            self.assertEqual(values["read-amplification"], {"value": 1.6})
            self.assertEqual(values["write-amplification"], {"value": 0.5})
        self.assertIn("| `rust/read/random` | 200 ns | 5,000,000 | 0.100 | 1.600 | 0.500 |", out)

    def test_shapes_are_variants_of_one_benchmark(self):
        self.criterion("cas/read/fat", 1.0, 1.0, 1.0, COUNTS)
        home = self.criterion("cas/read/tiny", 1.0, 1.0, 1.0, COUNTS)
        self.assertEqual(self.run_main("--criterion", home)[0], 0)
        report = json.loads(self.output.read_text())
        self.assertEqual(list(report), ["cas/read"])
        shapes = [variant["parameters"]["shape"] for variant in report["cas/read"]]
        self.assertEqual(shapes, ["fat", "tiny"])

    def test_a_benchmark_without_storage_has_only_times(self):
        home = self.criterion("cid/hash/fat", 3e6, 3e6, 3e6)
        status, out, _ = self.run_main("--criterion", home)
        self.assertEqual(status, 0)
        [variant] = json.loads(self.output.read_text())["cid/hash"]
        self.assertEqual(list(variant["measures"]), ["latency", "throughput"])
        self.assertIn("| `cid/hash/fat` | 3 ms | 333 |  |  |  |", out)

    def test_bad_results_fail_without_a_report(self):
        for change in (
            {"ops": 0},
            {"payload_bytes": 0},
            {"calls": -1},
            {"bytes_read": 1.5},
            {"extra": 1},
        ):
            with self.subTest(change):
                path = self.pytest("a/b/c", 1e-6, 1e-6, 1e-6, COUNTS | change)
                status, _, err = self.run_main("--pytest", path)
                self.assertEqual(status, 1)
                self.assertIn("a/b/c", err)
                self.assertFalse(self.output.exists())

    def test_other_names_fail(self):
        for name in ("read", "cas/read", "cas/read/tiny/2", "cas//tiny"):
            with self.subTest(name):
                path = self.pytest(name, 1e-6, 1e-6, 1e-6, COUNTS)
                status, _, err = self.run_main("--pytest", path)
                self.assertEqual(status, 1)
                self.assertIn("suite/operation/shape", err)

    def test_missing_and_repeated_benchmarks_fail(self):
        (self.dir / "criterion").mkdir()
        status, _, err = self.run_main("--criterion", self.dir / "criterion")
        self.assertEqual(status, 1)
        self.assertIn("no benchmark results", err)
        home = self.criterion("a/b/c", 1.0, 1.0, 1.0, COUNTS)
        path = self.pytest("a/b/c", 1e-6, 1e-6, 1e-6, COUNTS)
        status, _, err = self.run_main("--criterion", home, "--pytest", path)
        self.assertEqual(status, 1)
        self.assertIn("two benchmarks are named a/b/c", err)
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
