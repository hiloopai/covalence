"""Merge benchmark results into one Bencher Metric Format (BMF) version 1 file.

    python3 -I -B tools/glu/bmf.py --criterion DIR --pytest FILE --output bmf.json

Reads the results that Criterion saves under CRITERION_HOME and the file that
`pytest --benchmark-json` writes. Writes the BMF file, and prints the same
numbers as a Markdown table. The benchmark `suite/operation/shape` becomes the
variant `{"shape": ...}` of `suite/operation`. `docs/benchmarking.md` defines
the measures:

- `latency` (ns) and `throughput` (operations a second), from the median
  sample. The bounds are Criterion's confidence interval or
  pytest-benchmark's quartiles.
- `calls-per-op`, `read-amplification` and `write-amplification`, if the
  benchmark counts its storage calls. These are exact, so have no bounds.
"""

import argparse
import json
from pathlib import Path
import sys

# What a benchmark that counts its storage calls records for one iteration:
# storage.json beside Criterion's results, extra_info in pytest-benchmark's.
COUNTS = ("ops", "payload_bytes", "calls", "bytes_read", "bytes_written")
MEASURES = ("latency", "throughput", "calls-per-op", "read-amplification", "write-amplification")


def measures(name, median, lower, upper, counts):
    """The BMF measures of one benchmark, from the ns that one iteration took."""
    if counts is not None:
        if set(counts) != set(COUNTS):
            raise ValueError(f"{name}: expected the counts {', '.join(COUNTS)}")
        if any(type(value) is not int or value < 0 for value in counts.values()):
            raise ValueError(f"{name}: counts must be whole numbers")
        if not counts["ops"] or not counts["payload_bytes"]:
            raise ValueError(f"{name}: an iteration must do an operation and move a payload")
    if not 0 < lower <= median <= upper:
        raise ValueError(f"{name}: expected 0 < {lower} <= {median} <= {upper} ns")
    ops = counts["ops"] if counts else 1
    out = {
        "latency": {
            "value": median / ops,
            "lower_value": lower / ops,
            "upper_value": upper / ops,
        },
        "throughput": {
            "value": ops * 1e9 / median,
            "lower_value": ops * 1e9 / upper,
            "upper_value": ops * 1e9 / lower,
        },
    }
    if counts:
        payload = counts["payload_bytes"]
        out["calls-per-op"] = {"value": counts["calls"] / ops}
        out["read-amplification"] = {"value": counts["bytes_read"] / payload}
        out["write-amplification"] = {"value": counts["bytes_written"] / payload}
    return out


def criterion(home):
    """(name, measures) of each benchmark whose results are under `home`."""
    for path in sorted(home.glob("**/new/benchmark.json")):
        name = json.loads(path.read_text(encoding="utf-8"))["full_id"]
        median = json.loads(path.with_name("estimates.json").read_text(encoding="utf-8"))["median"]
        bounds = median["confidence_interval"]
        storage = path.with_name("storage.json")
        counts = json.loads(storage.read_text(encoding="utf-8")) if storage.exists() else None
        yield name, measures(
            name, median["point_estimate"], bounds["lower_bound"], bounds["upper_bound"], counts
        )


def pytest_benchmark(path):
    """(name, measures) of each benchmark in a pytest-benchmark JSON file."""
    for result in json.loads(path.read_text(encoding="utf-8"))["benchmarks"]:
        median, lower, upper = (result["stats"][key] * 1e9 for key in ("median", "q1", "q3"))
        yield result["name"], measures(
            result["name"], median, lower, upper, result["extra_info"] or None
        )


def merge(sources):
    """The measures by benchmark name, in order, from `(name, measures)` pairs."""
    report = {}
    for source in sources:
        found = False
        for name, values in source:
            if name.count("/") != 2 or not all(name.split("/")):
                raise ValueError(f"{name} is not named suite/operation/shape")
            if name in report:
                raise ValueError(f"two benchmarks are named {name}")
            report[name] = values
            found = True
        if not found:
            raise ValueError("a source has no benchmark results")
    return dict(sorted(report.items()))


def bmf(report):
    """The report as a BMF version 1 object."""
    out = {}
    for name, values in report.items():
        benchmark, shape = name.rsplit("/", 1)
        out.setdefault(benchmark, []).append({"parameters": {"shape": shape}, "measures": values})
    return out


def table(report):
    """The report as a Markdown table."""
    lines = [
        "| Benchmark | Latency | Operations/s | Calls/op | Read × | Write × |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for name, values in report.items():
        cells = [duration(values["latency"]["value"]), f"{values['throughput']['value']:,.0f}"]
        cells += [f"{values[key]['value']:.3f}" if key in values else "" for key in MEASURES[2:]]
        lines.append(f"| `{name}` | {' | '.join(cells)} |")
    return "\n".join(lines)


def duration(ns):
    for unit, size in (("s", 1e9), ("ms", 1e6), ("µs", 1e3)):
        if ns >= size:
            return f"{ns / size:.3g} {unit}" if ns < 1000 * size else f"{ns / size:.0f} {unit}"
    return f"{ns:.3g} ns"


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--criterion", type=Path, metavar="DIR", help="a CRITERION_HOME")
    parser.add_argument("--pytest", type=Path, metavar="FILE", help="a --benchmark-json file")
    parser.add_argument("--output", type=Path, required=True, metavar="FILE", help="the BMF file")
    args = parser.parse_args(argv)
    sources = []
    if args.criterion:
        sources.append(criterion(args.criterion))
    if args.pytest:
        sources.append(pytest_benchmark(args.pytest))
    if not sources:
        parser.error("name --criterion, --pytest or both")
    try:
        report = merge(sources)
    except (OSError, KeyError, ValueError) as error:
        print(f"bmf: {error!r}", file=sys.stderr)
        return 1
    args.output.write_text(json.dumps(bmf(report), indent=2) + "\n", encoding="utf-8")
    print(table(report))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
