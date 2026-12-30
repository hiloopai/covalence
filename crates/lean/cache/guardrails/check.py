"""Ratchet Lake library diagnostics without suppressing any source site."""

import csv
import json
import os
from pathlib import Path
import subprocess
import sys
from collections import Counter

HERE = Path(__file__).resolve().parent


def diagnostics():
    run = subprocess.run(
        [
            "cargo", "clippy", "--locked", "--no-deps", "-p", "covalence-lean-cache",
            "--lib", "--message-format=json", "--",
            "-Dmissing_docs", "-Dclippy::too_many_lines", "-Wclippy::unwrap_used",
            "-Wclippy::print_stdout", "-Wclippy::print_stderr",
            "-Wclippy::disallowed_types", "-Wclippy::disallowed_methods",
        ],
        env={**os.environ, "CLIPPY_CONF_DIR": str(HERE)},
        stdout=subprocess.PIPE,
        text=True,
    )
    for line in run.stdout.splitlines():
        event = json.loads(line)
        if event["reason"] != "compiler-message":
            continue
        message = event["message"]
        if message["level"] == "error":
            print(message["rendered"], file=sys.stderr)
        elif message["level"] == "warning" and event["target"]["name"] == "covalence_lean_cache":
            span = next(s for s in message["spans"] if s["is_primary"])
            path = Path(span["file_name"]).relative_to("crates/lean/cache/src")
            yield (str(path), message["code"]["code"].removeprefix("clippy::")), message["rendered"]
    run.check_returncode()


def main():
    with (HERE / "baseline.csv").open() as file:
        budget = Counter()
        for row in csv.DictReader(file):
            path = row.pop("file")
            for lint, count in row.items():
                budget[path, lint] = int(count)
    actual = Counter()
    for key, rendered in diagnostics():
        actual[key] += 1
        if actual[key] > budget[key]:
            print(rendered, file=sys.stderr)
    if actual != budget:
        for path, lint in sorted((actual - budget) | (budget - actual)):
            print(f"{path}: {lint} {budget[path, lint]} -> {actual[path, lint]}", file=sys.stderr)
        sys.exit("Fix new warnings and lower the baseline for removed ones.")


if __name__ == "__main__":
    main()
