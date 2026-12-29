"""Build one generated Lean import graph with stock Lake and a local event log."""

import argparse
import json
import os
import re
import shutil
import signal
import subprocess
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path
from statistics import median
from tempfile import TemporaryDirectory
from time import perf_counter

from covalence import Cas
from covalence.events import EventIndex
from covalence.refs import SqliteRefs

CHAINS = [[f"{letter}{i}" for i in range(3)] for letter in "ABCD"]
LAKE = ["lake", "--no-cache", "--no-ansi"]
BUILD = Path(".lake/build")


def fixture(src):
    """Generate four chains sharing Base, then import all four tips in Join."""
    (src / "Dag").mkdir(parents=True)
    (src / "lakefile.toml").write_text('name = "dag"\n[[lean_lib]]\nname = "Dag"\n')
    (src / "Dag/Base.lean").write_text("def vBase : Nat := 1\n")
    for chain in CHAINS:
        prev = "Base"
        for name in chain:
            (src / f"Dag/{name}.lean").write_text(
                f"import Dag.{prev}\ndef v{name} := v{prev} + 1\n"
                + "".join(
                    f"theorem t{name}_{i} : v{name} + {i} = {i} + v{name} := Nat.add_comm ..\n"
                    for i in range(128)
                )
            )
            prev = name
    (src / "Dag/Join.lean").write_text(
        "".join(f"import Dag.{c[-1]}\n" for c in CHAINS)
        + "def answer := "
        + " + ".join(f"v{c[-1]}" for c in CHAINS)
        + "\n"
    )
    (src / "Check.lean").write_text("import Dag.Join\nexample : answer = 16 := by rfl\n")


def plan(batch):
    """Map each Lake target to (new modules, all prerequisite work units)."""
    jobs = {"Base": (["Base"], [])}
    for chain in CHAINS:
        deps = ["Base"]
        groups = [chain] if batch else [[name] for name in chain]
        for group in groups:
            jobs[group[-1]] = (group, deps)
            deps = [*deps, group[-1]]
    jobs["Join"] = (["Join"], list(jobs))
    return jobs


def build(work, target, expected, kill=False):
    """Run a Lake worker and check actual compilations, not replayed trace logs."""
    cmd = [*LAKE, "build", f"+Dag.{target}"]
    with subprocess.Popen(
        cmd,
        cwd=work,
        start_new_session=True,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    ) as proc:
        log, built = [], []
        for line in proc.stdout:
            log.append(line)
            if match := re.search(r"\bBuilt Dag\.(\w+) ", line):
                built.append(match[1])
            if kill and built == ["A0"]:
                os.killpg(proc.pid, signal.SIGKILL)
                if proc.wait() != -signal.SIGKILL:
                    raise RuntimeError("missed preemption")
                return False
        if proc.wait() or kill or sorted(built) != sorted(expected):
            raise RuntimeError(f"expected {expected}, got:\n{''.join(log)}")
    return True


def restore(cas, work, manifests, stats):
    """Materialize only the requested manifests, checking every block."""
    start = perf_counter()
    files = {path: cid for manifest in manifests for path, cid in manifest.items()}
    if not files:
        return
    blocks = cas.get_many(list(files.values()), max_bytes=256 << 20)
    for path, data in zip(files, blocks, strict=True):
        if data is None:
            raise RuntimeError(f"missing artifact: {path}")
        dest = work / BUILD / path
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(data)
        stats["get_bytes"] += len(data)
    stats["gets"] += 1
    stats["restore_ms"] += 1000 * (perf_counter() - start)


def project(position, cid, value):
    """Index completions by target and replay their artifact links."""
    event = value.to_native()
    return event["target"], (event["target"], event["files"])


def publish(cas, refs, work, target, group, stats):
    """Commit the worker's new outputs before publishing the completion root."""
    start = perf_counter()
    root = work / BUILD
    files = {
        str(p.relative_to(root)): p.read_bytes()
        for p in root.rglob("*")
        if p.is_file() and p.name.split(".")[0] in group
    }
    for name in group:
        for ext in ("olean", "trace"):
            if not files.get(f"lib/lean/Dag/{name}.{ext}"):
                raise RuntimeError(f"missing {name}.{ext}")
    links = dict(zip(files, cas.put_many(list(files.values())), strict=True))
    stats["puts"] += 1
    stats["put_bytes"] += sum(map(len, files.values()))
    stats["save_ms"] += 1000 * (perf_counter() - start)

    start = perf_counter()
    event = cas.put_value({"target": target, "files": links}, profile="bdasl")
    head = refs.get("done")
    index = EventIndex(cas, head.root if head else None)
    new = index.append([(index.position + 1, event)], project)
    if head:
        refs.compare_and_swap("done", head.version, new)
    else:
        refs.create("done", new)
    stats["append_ms"] += 1000 * (perf_counter() - start)


def schedule(src, db, workers, jobs, stats, preempt=False):
    """Derive each wave from SQLite, without consulting old worker directories."""
    cas, refs = Cas.sqlite_simple(db), SqliteRefs(db)
    with ThreadPoolExecutor(len(CHAINS)) as pool:
        while True:
            start = perf_counter()
            head = refs.get("done")
            events = EventIndex(cas, head.root).replay(project) if head else []
            done = dict(events)
            stats["replay_ms"] += 1000 * (perf_counter() - start)
            if len(events) != len(done):
                raise RuntimeError("duplicate completion")
            if done.keys() == jobs.keys():
                return done
            pending = {}
            for target, (group, deps) in jobs.items():
                if target in done or not set(deps) <= done.keys():
                    continue
                work = shutil.copytree(src, workers / target)
                restore(cas, work, [done[d] for d in deps], stats)
                task = pool.submit(build, work, target, group, preempt and target == "A2")
                pending[task] = target
            if not pending:
                raise RuntimeError("stalled graph")
            killed = False
            for task in as_completed(pending):
                target = pending[task]
                if task.result():
                    publish(cas, refs, workers / target, target, jobs[target][0], stats)
                else:
                    killed = True
            if killed:
                return None  # Drain surviving workers, then discard scheduler state.


def trial(root, mode):
    """Time a clean build through final replay; verify outside the interval."""
    src, db, check = root / "src", root / "blocks.db", root / "check"
    fixture(src)
    stats = Counter()
    jobs = plan(mode in ("branch", "recover"))
    cpu = os.times()
    start = perf_counter()
    if mode == "lake":
        build(shutil.copytree(src, check), "Join", list(jobs))
    else:
        if mode == "recover":
            if schedule(src, db, root / "lost", jobs, stats, preempt=True) is not None:
                raise RuntimeError("expected a killed worker")
            shutil.rmtree(root / "lost")
            resume = perf_counter()
        done = schedule(src, db, root / "workers", jobs, stats)
        if mode == "recover":
            stats["resume_ms"] = 1000 * (perf_counter() - resume)
            retried = sorted(p.name for p in (root / "workers").iterdir())
            if retried != ["A2", "Join"] or list(done)[-2:] != retried:
                raise RuntimeError(f"unexpected recovery work: {retried}")
    stats["wall_ms"] = 1000 * (perf_counter() - start)
    # User + system time of the coordinator and waited-for children.
    stats["cpu_ms"] = 1000 * (sum(os.times()[:4]) - sum(cpu[:4]))
    if mode != "lake":
        restore(
            Cas.sqlite_simple(db, read_only=True),
            shutil.copytree(src, check),
            done.values(),
            Counter(),
        )
    subprocess.run(
        [*LAKE, "-q", "--rehash", "--no-build", "build", "+Dag.Join"], cwd=check, check=True
    )
    subprocess.run([*LAKE, "env", "lean", "Check.lean"], cwd=check, check=True)
    if mode == "recover":
        print("SIGKILL after A0; replayed", *list(done)[:-2], "→ fresh A2 → Join; answer = 16")
    return stats


def main():
    """Run the recovery demo or rotate clean trials within the caller's CPU budget."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bench", type=int, metavar="ROUNDS")
    args = parser.parse_args()
    if args.bench is not None and args.bench < 1:
        parser.error("need positive rounds")
    os.environ.update(LAKE_CACHE_DIR="", LAKE_ARTIFACT_CACHE="false")
    print("LEAN_NUM_THREADS:", os.getenv("LEAN_NUM_THREADS", "default"), flush=True)
    subprocess.run(["lean", "--version"], check=True)
    modes = ["lake", "module", "branch", "recover"] if args.bench else ["recover"]
    results = {mode: [] for mode in modes}
    for i in range(args.bench or 1):
        for mode in modes:
            with TemporaryDirectory() as tmp:
                stats = trial(Path(tmp), mode)
            results[mode].append(stats)
            print(i + 1, mode, "OK", json.dumps(stats), flush=True)
        modes = modes[1:] + modes[:1]
    if not args.bench:
        return
    for mode, rows in results.items():
        print(
            "median",
            mode,
            json.dumps({k: round(median(r[k] for r in rows), 2) for k in rows[0]}),
        )


if __name__ == "__main__":
    main()
