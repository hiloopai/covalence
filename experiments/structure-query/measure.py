"""Measure one in-memory Prolly workload against the reference WASM export."""

import argparse
import csv
import hashlib
import importlib.metadata
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile
from time import perf_counter_ns

from verifier import DEFAULT_GAS, MODULE_CID, Verifier


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def read_proof(path, blocks):
    keys = [bytes.fromhex(line) for line in path.read_text().splitlines()]
    if not keys or len(set(keys)) != len(keys):
        raise ValueError(f"invalid recorded proof in {path}")
    return {key: blocks[key] for key in keys}


def positive_count(value):
    value = int(value)
    if value < 1:
        raise argparse.ArgumentTypeError("trials must be positive")
    return value


def measure(args, fixture):
    # The producer exits before loading WASM. It asserts that walking and
    # serving each canonical request independently yield the fixture's answer.
    subprocess.run([args.native, fixture, str(args.trials)], check=True)
    root = (fixture / "root").read_bytes()
    blocks = {
        bytes.fromhex(f.name): f.read_bytes() for f in (fixture / "blocks").iterdir()
    }
    wasm = args.wasm.read_bytes()
    before = perf_counter_ns()
    verifier = Verifier(wasm)
    module_ns = perf_counter_ns() - before
    before = perf_counter_ns()
    verifier.admit(root, blocks)
    admission_ns = perf_counter_ns() - before
    closure = {"blocks": len(blocks), "bytes": sum(map(len, blocks.values()))}

    cases = []
    for path in sorted((fixture / "requests").iterdir()):
        wire = (path / "request").read_bytes()
        expected = (path / "expected").read_bytes()
        proof = read_proof(path / "proof", blocks)
        # Exercise the caller-supplied request entry point in a separate process.
        # Its filesystem I/O and one-off admission are outside all mode clocks.
        response = path / "served"
        subprocess.run(
            [args.native, "serve", path / "request", fixture / "blocks", response],
            check=True,
        )
        served_proof = {
            bytes.fromhex(f.name): f.read_bytes() for f in (response / "proof").iterdir()
        }
        if served_proof != proof or (response / "answer").read_bytes() != expected:
            raise ValueError(f"{path.name}: serving differs from recorded native reads")
        with (path / "timings.csv").open(newline="") as timings:
            native_timings = list(csv.DictReader(timings))
        cases.append((path.name, wire, proof, expected, native_timings))
    del blocks

    results = []
    for case, wire, proof, expected, native_timings in cases:
        durations = {"full_walk": [], "block_walk": [], "vouched": [], "verified_replay": []}
        for row in native_timings:
            values = durations[row["mode"]]
            if len(values) != int(row["iteration"]):
                raise ValueError("duplicate or missing native timing")
            values.append(int(row["duration_ns"]))
        for _ in range(args.trials):
            # Fresh WASM instance and proof-only resolver. No answer from
            # the producer passes into verification.
            before = perf_counter_ns()
            answer = verifier.verify(wire, proof)
            elapsed = perf_counter_ns() - before
            if answer != expected:
                raise ValueError(f"{case}: replay differs from oracle")
            durations["verified_replay"].append(elapsed)
        if any(len(rows) != args.trials for rows in durations.values()):
            raise ValueError(f"{case}: incomplete samples")
        results.append({
            "case": case,
            "request_drisl_hex": wire.hex(),
            "answer_drisl_sha256": sha256(expected),
            "answer_bytes": len(expected),
            "proof_block_cids_hex": [key.hex() for key in proof],
            "proof_block_bytes": sum(map(len, proof.values())),
            "all_modes_equal_expected": True,
            "durations_ns": durations,
        })
    return {
        "classification": "MEASURED",
        "workload": "1024 even 32-bit big-endian keys from 0 through 2046. Value = key/2 except key 0 maps to null.",
        "root_cid_hex": root.hex(),
        "closure": closure,
        "trials_per_request_per_mode": args.trials,
        "module_initialization_ns": module_ns,
        "root_admission_ns": admission_ns,
        "module_cid": MODULE_CID,
        "gas_per_replay": DEFAULT_GAS,
        "wasm_sha256": sha256(wasm),
        "native_binary_sha256": sha256(args.native.read_bytes()),
        "python_version": platform.python_version(),
        "wasmtime_version": importlib.metadata.version("wasmtime"),
        "machine": platform.machine(),
        "kernel": platform.release(),
        "cpu_affinity_count": len(os.sched_getaffinity(0)),
        "requests": results,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--native", type=Path, required=True, help="Rust release example")
    parser.add_argument("--wasm", type=Path, required=True, help="CID-pinned WASM module")
    parser.add_argument("--trials", type=positive_count, default=25)
    args = parser.parse_args()
    args.native = args.native.resolve(strict=True)
    with tempfile.TemporaryDirectory() as directory:
        result = measure(args, Path(directory))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
