"""Run both directory builders in bounded Linux processes, emitting JSON Lines."""

import argparse
import json
import resource
import subprocess
from pathlib import Path


def limits():
    for kind, cap in ((resource.RLIMIT_AS, 4_000_000_000), (resource.RLIMIT_FSIZE, 32 << 30)):
        soft, hard = resource.getrlimit(kind)
        soft = cap if soft == resource.RLIM_INFINITY else min(soft, cap)
        resource.setrlimit(kind, (soft, hard))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("scratch", type=Path, help="existing disk-backed directory")
    parser.add_argument("--entries", type=int, default=1_000_000)
    args = parser.parse_args()
    roots = []
    for mode in ("bulk", "incremental"):
        run = subprocess.run(
            [args.binary.resolve(), mode, args.scratch, "--entries", str(args.entries)],
            check=True, stdout=subprocess.PIPE, text=True, preexec_fn=limits, timeout=1800,
        )
        row = json.loads(run.stdout)
        measured = (row["mode"], row["entries"], row["rank_nth_pairs_checked"])
        if measured != (mode, args.entries, args.entries):
            raise ValueError("unexpected benchmark result")
        print(run.stdout.strip(), flush=True)
        roots.append(row["root"])
    if roots[0] != roots[1]:
        raise ValueError("builders produced different roots")


if __name__ == "__main__":
    main()
