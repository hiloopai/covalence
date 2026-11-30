"""Check the Wasmtime implementation against the generated Lean vectors."""

import json
from pathlib import Path
import unittest

import wasmtime

from filter_runtime import MAX_PATH, PREFIX, cached, compile_guest, evaluator, key, reference


class FilterTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.guest = compile_guest()
        vectors = Path(__file__).resolve().parents[2] / "prototypes/cas-provider-laws/vectors/git-file-filter.json"
        cls.rows = json.loads(vectors.read_bytes())["rows"]

    def test_vectors_and_cache(self):
        run = evaluator(self.guest)
        replay = cached(run)
        seen = set()
        for row in self.rows:
            path, prefix = bytes(row["path"]), bytes(row["prefix"])
            cost = 1 + len(path) + len(prefix)
            self.assertEqual(cost, row["abstract_cost"])
            self.assertEqual(row["abstract_fuel_trials"], [
                {"fuel": cost - 1, "result": None},
                {"fuel": cost, "result": row["score"]},
                {"fuel": cost + 1, "result": row["score"]},
            ])
            self.assertEqual(reference(path, prefix), row["score"])
            self.assertEqual(run(path, prefix), row["score"])
            self.assertEqual(replay(path, prefix), (row["score"], (path, prefix) in seen))
            seen.add((path, prefix))

    def test_exact_runtime_fuel_boundary_replays(self):
        row = self.rows[0]
        args = bytes(row["path"]), bytes(row["prefix"])

        def outcome(fuel):
            try:
                return evaluator(self.guest, fuel)(*args)
            except wasmtime.Trap as trap:
                self.assertEqual(trap.trap_code, wasmtime.TrapCode.OUT_OF_FUEL)
                return None

        low, high = 0, 80_000
        self.assertIsNone(outcome(low))
        self.assertEqual(outcome(high), row["score"])
        while high - low > 1:
            mid = (high + low) // 2
            if outcome(mid) is None:
                low = mid
            else:
                high = mid
        for _ in range(3):
            self.assertIsNone(outcome(low))
            self.assertEqual(outcome(high), row["score"])

        calls = []

        def too_little(*args):
            calls.append(args)
            return evaluator(self.guest, low)(*args)

        replay = cached(too_little)
        for _ in range(2):
            with self.assertRaises(wasmtime.Trap) as error:
                replay(*args)
            self.assertEqual(error.exception.trap_code, wasmtime.TrapCode.OUT_OF_FUEL)
        self.assertEqual(calls, [args, args])
        self.assertEqual(cached(evaluator(self.guest, high))(*args), (row["score"], False))

    def test_abi_limits(self):
        path, prefix = b"/" * (MAX_PATH - 1) + b"e", b"\n" * PREFIX
        self.assertEqual(evaluator(self.guest)(path, prefix), 129)
        with self.assertRaises(ValueError):
            key(path + b"x", prefix)
        with self.assertRaises(ValueError):
            key(path, prefix + b"x")
        with self.assertRaises(TypeError):
            key(bytearray(path), prefix)


if __name__ == "__main__":
    unittest.main()
