"""Measure a local complete pack with stock Git or the kernel import driver (Linux)."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import time


PIN = "ffc253263a1375a65fa6c9f62a893e9767fbebfa"


def text(*command):
    return subprocess.check_output(command, text=True).strip()


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def run(repo, driver, output, reader):
    git = ["git", "--git-dir", str(repo)]
    head = text(*git, "rev-parse", "HEAD")
    if head != PIN or text(*git, "rev-parse", "--is-shallow-repository") != "true":
        raise ValueError("expected a shallow, bare checkout of the pinned Linux v6.6 commit")
    (pack,) = sorted((repo / "objects/pack").glob("*.pack"))
    index = pack.with_suffix(".idx")
    stats = dict(line.split(": ", 1) for line in text(*git, "count-objects", "-v").splitlines())
    if (stats["count"], stats["packs"]) != ("0", "1") or "alternate" in stats:
        raise ValueError("expected one complete pack without loose or alternate objects")
    output.mkdir(parents=True, exist_ok=False)
    sample = dict(
        schema=1, pin=head, commits=int(text(*git, "rev-list", "--count", "HEAD")),
        head_tree=text(*git, "rev-parse", "HEAD^{tree}"), objects=int(stats["in-pack"]),
        shallow_boundaries=sorted((repo / "shallow").read_text().splitlines()),
        pack_bytes=pack.stat().st_size, index_bytes=index.stat().st_size,
        pack_sha256=digest(pack), index_sha256=digest(index), git=text("git", "--version"),
        kernel=platform.release(), architecture=platform.machine(), loadavg=os.getloadavg(),
        allowed_cpus=len(os.sched_getaffinity(0)), cache="OS-managed; pack and index read for SHA-256 before timing",
    )
    command = [*git, "fsck", "--full", "--no-reflogs"]
    if driver:
        command = [str(driver), str(index), sample["head_tree"], str(output / "cas.sqlite"), reader]
        sample["driver_sha256"] = digest(driver)
    sample["command"] = command
    with tempfile.TemporaryFile(mode="w+") as usage:
        start = time.monotonic_ns()
        completed = subprocess.run(
            ["/usr/bin/time", "-q", "-f", "%M %U %S", "-o", f"/proc/self/fd/{usage.fileno()}", *command],
            pass_fds=(usage.fileno(),), capture_output=True, text=True,
        )
        sample["wall_ns"] = time.monotonic_ns() - start
        usage.seek(0)
        rss, user, system = usage.read().strip().split()
    sample.update(max_rss_kib=int(rss), cpu_user_s=float(user), cpu_system_s=float(system),
                  exit_code=completed.returncode, stdout=completed.stdout, stderr=completed.stderr)
    sample["sqlite_bytes"] = sum(path.stat().st_size for path in output.glob("cas.sqlite*"))
    print(json.dumps(sample, indent=2), flush=True)
    completed.check_returncode()
    if driver:
        fields = dict(field.split("=", 1) for field in completed.stdout.split())
        if int(fields["objects"]) != sample["objects"] or fields["head_tree"] != sample["head_tree"]:
            raise ValueError("candidate count or HEAD tree differs from stock Git")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo", type=Path)
    parser.add_argument("output", type=Path, help="new directory for this trial's database")
    parser.add_argument("--driver", type=Path, help="candidate binary (default: stock git fsck)")
    parser.add_argument("--reader", choices=("gix", "readat"), default="gix")
    args = parser.parse_args()
    sys.exit(run(args.repo.resolve(), args.driver and args.driver.resolve(), args.output.resolve(), args.reader))
