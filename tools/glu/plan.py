"""Plan the CI jobs a pull request needs, failing closed to a full run.

`glu ci` runs every job. On a pull request, CI runs only the jobs and
packages that the change can affect:

- A file in a workspace package's directory affects that package and every
  workspace package that depends on it (normal, dev or build dependency).
- A file in a listed area outside the packages, such as `proofs/` or
  `prototypes/cas-provider-laws/`, affects every package whose tracked files
  mention that area, and the jobs listed for it.
- A listed documentation file affects no package; the lint job still runs.
- Anything else runs everything: manifests, `Cargo.lock`, the toolchain and
  Nix pins, CI and `glu` sources, vendored sources, deletions, renames, mode
  changes, symlinks and submodules, an empty or unreadable diff, and any
  path not listed here.

Lint, documentation, packaging and the Rust build always check the whole
workspace, as `glu ci` does, so that each package builds with the features
the workspace unifies.

Rust tests run in shards, listed in `SHARDS`. Every shard builds with the
same package selection and features as `glu ci`'s single
`cargo test --workspace`, so it compiles the same test binaries, and runs only
its own: a shard lists `(package, target)` test binaries, and `glu` skips the
others. A shard names whole packages or single targets of a package; the last
shard takes every package no other shard names, the doctests and the example
builds, so each test belongs to exactly one shard. A targeted plan keeps the
binaries of the affected packages, and the doctests and examples when an
affected package has them.

The plan is JSON on standard output:

    {"version": 2, "full": bool, "reasons": [...], "packages": [...],
     "proofs": bool, "jobs": [...],
     "shards": [{"name", "proofs", "tests": [{"package", "target"}...],
                 "doc", "examples", "variants": [...]}...],
     "known": [{"package", "target"}...]}

A test target is `lib:NAME`, `bin:NAME`, `test:NAME`, `bench:NAME`, or
`example-test:NAME` for an example that sets `test = true`.
`known` lists every test binary of the whole layout. A shard's runner skips
the known binaries of other shards and fails on any other binary, so a test
binary that no shard names cannot pass unrun.
`proofs` says whether the build job builds the proof components; a shard's
`proofs` says whether it builds them before its tests. A shard's `variants`
are packages it also tests with the other features `glu ci` tries.

`glu ci --plan FILE --job JOB` runs one job of a plan. The `verdict` command
checks CI's job results against the plan, and fails unless every planned job
succeeded and every other job was skipped.
"""

import argparse
import fnmatch
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib

VERSION = 2
ROOT = Path(__file__).resolve().parents[2]

# Paths that change how everything builds or runs. Any match runs everything,
# as does any path that matches nothing below.
FULL = (
    "Cargo.toml",
    "Cargo.lock",
    "*/Cargo.toml",
    "rust-toolchain.toml",
    "flake.nix",
    "flake.lock",
    ".cargo/*",
    ".github/*",
    ".gitignore",
    ".envrc",
    ".devcontainer/*",
    "bin/*",
    "tools/glu/*",
    "vendor/*",
)

# Files no CI job reads, other than the lint job's changelog check.
# test_plan.py checks that no workspace source names them.
DOCUMENTATION = (
    "AGENTS.md",
    "CHANGELOG.md",
    "CONTRIBUTING.md",
    "README.md",
    "SECURITY.md",
    ".readthedocs.yaml",
    ".github/ISSUE_TEMPLATE/*",
    # The Python guide and design notes, which only the Pages workflow builds.
    "docs/*",
)

# Areas outside the workspace packages: (path prefix, text that a package
# reading the area contains, jobs that read the area). A package whose
# tracked files contain any of the texts counts as reading the area.
AREAS: tuple[tuple[str, tuple[str, ...], tuple[str, ...]], ...] = (
    ("experiments/git-file-query/", ("git-file-query",), ()),
    ("experiments/structure-query/", ("structure-query",), ()),
    ("formal/", ("formal/",), ()),
    ("proofs/", ("proofs/",), ()),
    ("prototypes/cas-provider-laws/", ("cas-provider-laws",), ("replay", "mounted-replay")),
    ("prototypes/micro-wasm-salsa/", ("micro-wasm-salsa",), ()),
    ("prototypes/milawa-corpus/", ("milawa-corpus",), ("milawa",)),
    ("scripts/proofs/", ("scripts/proofs",), ()),
    ("tools/lean/", ("tools/lean",), ()),
)

# Packages whose tests read files of packages they do not depend on, found by
# test_plan.py. Each reader counts as a dependent of the packages it reads.
READS = {
    # Node replays the same core v1 fixtures as the native bindings.
    "covalence-js": ("covalence-lib-wasm",),
    # Its tests check the npm manifest, the JavaScript tests and the Python
    # test requirements that glu uses.
    "covalence-tools-glu": ("covalence-js", "covalence-python"),
}

# Jobs outside the Rust test shards, and the packages each one builds. A job
# runs when any of its packages is affected.
JOBS: dict[str, tuple[str, ...] | str | None] = {
    "lint": None,  # always
    "doc": "*",  # any affected package
    "build": "*",
    "python": ("covalence-python",),
    "js": ("covalence-js",),
    # The workspace packages this project's manifest names by path.
    "milawa": "prototypes/milawa-corpus/Cargo.toml",
    # prototypes/cas-provider-laws/replay/workspace_vectors/run.sh
    "replay": ("covalence-cas-workspace",),
    # ci.yml's side jobs: the packages each builds, tests or copies test files
    # from. test_plan.py checks these against the paths its steps name.
    "lake": ("covalence-lean-cache",),
    "independent-client": ("covalence-cas-mount",),
    "kernel-checker": (
        "covalence-lean-kernel-checker",
        # Its license step reads the policy in crates/python/about.toml.
        "covalence-python",
    ),
    "mounted-lookup-scale": ("covalence-cas-mount", "covalence-cas-mount-workspace"),
    "mounted-overlayfs": ("covalence-cas-overlay",),
    "mounted-replay": ("covalence-cas-mount", "covalence-cas-mount-workspace"),
}

# Files read directly by jobs outside their Cargo packages.
JOB_INPUTS = {
    "lake": (
        "crates/cas/mount/clients/independent/lean/*",
        "crates/python/about.toml",
    ),
}

# Packages whose tests read the proof components `glu build` writes under
# target/glu. A shard holding one builds the components first.
PROOF_READERS = ("covalence-app-algebra", "covalence-wasm-runtime")
# Packages that mention target/glu without reading what glu builds there.
PROOF_WRITERS = ("covalence-proof-wasm", "covalence-tools-glu")

class Units:
    """A shard of library and binary unit tests: those of `packages`, or,
    with None, of every package no other unit-test shard names. `--lib`
    builds every library's unit tests, so each such shard builds them all and
    runs only its own."""

    def __init__(self, packages=None):
        self.packages = frozenset(packages) if packages is not None else None

# Packages that glu also tests with other features, one `cargo test -p` each,
# and the shard that runs those tests when the package is affected.
VARIANTS = ("covalence-blob-verify", "covalence-cas-kv", "covalence-cas-object-index")
VARIANT_SHARD = "variants"

# The features `glu ci` enables on the command line of its workspace tests.
TEST_FEATURES = (("covalence-cas-vfs", "sqlite-copy"),)

# Rust test shards, balanced on hosted test times. Each entry maps a package
# to None (all of its tests) or to target names: `test:NAME` and the like, or
# `rest` for the targets no other shard names. A tuple of directory patterns
# takes the packages in matching directories that no earlier shard names; the
# last shard has no filter and takes all the remaining packages, with the
# doctests and examples. The unit-test shards take every library and binary
# unit test.
SHARDS = (
    ("hol-iter", {"covalence-math-hol": ("test:nat_iter",)}),
    (
        "hol-recursion",
        {"covalence-math-hol": ("test:nat_recursion",), "covalence-kernel": None},
    ),
    (
        "hol-arithmetic",
        {
            "covalence-math-hol": ("test:nat_arithmetic", "rest"),
            "covalence-math-bytes": None,
            "covalence-math-list": None,
            "covalence-math-nat": None,
            "covalence-tcb-kernel": None,
        },
    ),
    (
        "wasm-components",
        {
            "covalence-wasm-runtime": ("test:components",),
            "covalence-app-algebra": None,
            "covalence-proof-wasm": None,
        },
    ),
    ("wasm-hol", {"covalence-wasm-runtime": ("test:hol", "test:totalized", "rest")}),
    # The two longest library unit tests, about two minutes each, run in
    # different shards.
    (
        "units-wasm",
        Units({"covalence-app-algebra", "covalence-proof-wasm", "covalence-wasm-runtime"}),
    ),
    ("units", Units()),
    (
        "cas-fs",
        (
            "crates/cas/mount",
            "crates/cas/mount-workspace",
            "crates/cas/overlay",
            "crates/cas/vfs",
            "crates/cas/workspace",
        ),
    ),
    ("cas", ("crates/blob/*", "crates/cas/*", "crates/kv/*", "crates/sqlite/*")),
    # Each variant is its own `cargo test -p` build; together about 3m40s.
    (VARIANT_SHARD, ()),
    ("rest", None),
)


DEPENDENCY_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")


class Workspace:
    """The workspace packages, their dependencies, targets and files."""

    def __init__(self, packages, root=ROOT, mentions=None, *, cargo_overrides=False):
        """Index `cargo metadata --no-deps` packages relative to `root`."""
        self.root = Path(root)
        self.cargo_overrides = cargo_overrides
        self.dirs = {}
        self.deps = {}
        self.targets = {}
        self.required = {}
        self.features = {}
        self.manifest_deps = {}
        for package in packages:
            name = package["name"]
            directory = Path(package["manifest_path"]).parent
            self.dirs[name] = directory.relative_to(self.root).as_posix()
            self.deps[name] = {
                Path(dep["path"]).as_posix() for dep in package["dependencies"] if dep.get("path")
            }
            self.targets[name] = targets(package["targets"])
            self.required[name] = required_features(package["targets"])
            self.features[name] = package.get("features", {})
            self.manifest_deps[name] = package["dependencies"]
        self.by_dir = {
            (self.root / directory).as_posix(): name for name, directory in self.dirs.items()
        }
        self.dependents = {name: set() for name in self.dirs}
        for name, paths in self.deps.items():
            for path in paths:
                if path in self.by_dir:
                    self.dependents[self.by_dir[path]].add(name)
        for reader, read in READS.items():
            for name in read:
                if reader in self.dirs and name in self.dirs:
                    self.dependents[name].add(reader)
        self._mentions = mentions or self._git_mentions

    def owner(self, path):
        """The package whose directory is or holds `path`, or None."""
        best = None
        for name, directory in self.dirs.items():
            if (path == directory or path.startswith(directory + "/")) and (
                best is None or len(directory) > len(self.dirs[best])
            ):
                best = name
        return best

    def closure(self, names):
        """`names` and every package that depends on them."""
        seen, stack = set(names), list(names)
        while stack:
            for dependent in self.dependents[stack.pop()]:
                if dependent not in seen:
                    seen.add(dependent)
                    stack.append(dependent)
        return seen

    def dependency_paths(self, names):
        """The absolute paths of the named workspace packages and their path dependencies."""
        paths = {(self.root / self.dirs[name]).as_posix() for name in names}
        stack = list(paths)
        while stack:
            directory = stack.pop()
            unseen = self.deps.get(self.by_dir.get(directory), set()) - paths
            paths.update(unseen)
            stack.extend(unseen)
        return paths

    def path_dependencies(self, manifest):
        """Workspace packages that the Cargo manifest at `manifest` names by path."""
        directory = (self.root / manifest).parent
        data = tomllib.loads((self.root / manifest).read_text(encoding="utf-8"))
        tables = [data.get(key, {}) for key in DEPENDENCY_TABLES]
        for target in data.get("target", {}).values():
            tables += [target.get(key, {}) for key in DEPENDENCY_TABLES]
        by_dir = {directory: name for name, directory in self.dirs.items()}
        out = set()
        for table in tables:
            for spec in table.values():
                if isinstance(spec, dict) and "path" in spec:
                    path = os.path.relpath(directory / spec["path"], self.root)
                    if Path(path).as_posix() not in by_dir:
                        raise ValueError(f"{manifest} names {path}, not a workspace package")
                    out.add(by_dir[Path(path).as_posix()])
        return out

    def enabled_features(self):
        """Each package's features in a `cargo test --workspace` with
        `TEST_FEATURES`: defaults, the features members ask of each other, and
        what those enable. Optional dependencies count as enabled, so this
        over-approximates."""
        enabled = {name: set() for name in self.dirs}
        queue = []

        def enable(package, feature):
            if feature not in enabled[package]:
                enabled[package].add(feature)
                queue.append((package, feature))

        member_deps = {name: {} for name in self.dirs}
        for name in self.dirs:
            if "default" in self.features[name]:
                enable(name, "default")
            for dep in self.manifest_deps[name]:
                target = self.by_dir.get(Path(dep.get("path") or "").as_posix())
                if target is None:
                    continue
                member_deps[name][dep.get("rename") or dep["name"]] = target
                for feature in dep.get("features", []):
                    enable(target, feature)
                if dep.get("uses_default_features", True) and "default" in self.features[target]:
                    enable(target, "default")
        for package, feature in TEST_FEATURES:
            if package in enabled:
                enable(package, feature)
        while queue:
            package, feature = queue.pop()
            for entry in self.features[package].get(feature, []):
                if entry.startswith("dep:"):
                    continue
                if "/" in entry:
                    dep, sub = entry.split("/", 1)
                    target = member_deps[package].get(dep.rstrip("?"))
                    if target is not None:
                        enable(target, sub)
                elif entry in self.features[package]:
                    enable(package, entry)
        return enabled

    def runnable(self):
        """Each package's test targets whose required features are enabled."""
        enabled = self.enabled_features()
        return {
            name: [
                target
                for target in targets
                if all(
                    "/" in feature or feature in enabled[name]
                    for feature in self.required[name].get(
                        target.replace("example-test:", "example:"), ()
                    )
                )
            ]
            for name, targets in self.targets.items()
        }

    def mentions(self, texts):
        """Packages with a tracked file containing any of `texts`."""
        return self._mentions(texts)

    def _git_mentions(self, texts):
        args = ["git", "grep", "-l", "-I", "-F"]
        for text in texts:
            args += ["-e", text]
        result = subprocess.run(
            args + ["--", *self.dirs.values()],
            cwd=self.root,
            capture_output=True,
            text=True,
        )
        if result.returncode not in (0, 1):
            raise RuntimeError(f"git grep failed: {result.stderr.strip()}")
        return {self.owner(path) for path in result.stdout.splitlines()} - {None}


LIBRARY_KINDS = ("lib", "rlib", "proc-macro", "cdylib", "staticlib", "dylib")


def target_name(target):
    kind = target["kind"][0]
    return f"{'lib' if kind in LIBRARY_KINDS else kind}:{target['name']}"



def required_features(raw):
    """Each target's required features, by `kind:name`."""
    return {
        target_name(target): target["required-features"]
        for target in raw
        if target.get("required-features")
    }


def targets(raw):
    """The test-relevant targets of a package, as `kind:name` or `doc`."""
    out = []
    for target in raw:
        kind = target["kind"][0]
        if kind in LIBRARY_KINDS:
            if target.get("test", True):
                out.append(target_name(target))
            if target.get("doctest", False):
                out.append("doc")
        elif kind in ("bin", "test") or (kind == "bench" and target.get("test")):
            if target.get("test", True):
                out.append(f"{kind}:{target['name']}")
        elif kind == "example":
            # `cargo test` builds every example to check that it compiles,
            # and runs those that set `test = true`.
            out.append(f"example:{target['name']}")
            if target.get("test"):
                out.append(f"example-test:{target['name']}")
    return sorted(set(out))


def matches(path, patterns):
    return any(fnmatch.fnmatchcase(path, pattern) for pattern in patterns)


def shard_layout(workspace):
    """Each shard's units: package name to its targets, all of them for a
    package the shard takes whole."""
    assigned = {}  # package -> {target: shard}
    whole = {}  # package -> shard
    layout = []
    for name, spec in SHARDS:
        units = {}
        if isinstance(spec, Units):
            pass
        elif spec is None or isinstance(spec, tuple):
            for package, directory in sorted(workspace.dirs.items()):
                if package in whole or package in assigned:
                    continue
                if spec is None or matches(directory, spec):
                    units[package] = None
                    whole[package] = name
        else:
            for package, wanted in spec.items():
                if package not in workspace.dirs:
                    raise ValueError(f"shard {name} names unknown package {package}")
                if package in whole:
                    raise ValueError(f"{package} is in shard {whole[package]} and {name}")
                if wanted is None:
                    if package in assigned:
                        raise ValueError(f"{package} is split, but {name} takes all of it")
                    units[package] = None
                    whole[package] = name
                    continue
                units[package] = []
                for target in wanted:
                    if target != "rest" and target not in workspace.targets[package]:
                        raise ValueError(f"{package} has no target {target}")
                    if target in assigned.setdefault(package, {}):
                        raise ValueError(f"{package} {target} is in two shards")
                    assigned[package][target] = name
                    units[package].append(target)
        layout.append((name, units))
    for package, chosen in assigned.items():
        rests = [shard for target, shard in chosen.items() if target == "rest"]
        if len(rests) != 1:
            raise ValueError(f"{package} is split, so exactly one shard takes its rest")
        named = set(chosen) - {"rest"}
        rest = [target for target in workspace.targets[package] if target not in named]
        for shard, units in layout:
            if package in units and units[package] is not None:
                units[package] = sorted(
                    target
                    for wanted in units[package]
                    for target in (rest if wanted == "rest" else [wanted])
                )
    for _, units in layout:
        for package, unit in units.items():
            if unit is None:
                units[package] = list(workspace.targets[package])
    unit_shards = [(name, spec) for name, spec in SHARDS if isinstance(spec, Units)]
    if [spec.packages for _, spec in unit_shards].count(None) != 1:
        raise ValueError("exactly one unit-test shard takes the packages no other names")
    named = [package for _, spec in unit_shards if spec.packages for package in spec.packages]
    if len(named) != len(set(named)) or not set(named) <= set(workspace.dirs):
        raise ValueError("unit-test shards name unknown packages or a package twice")

    def unit_shard(package):
        return next(
            name
            for name, spec in unit_shards
            if spec.packages is None or package in spec.packages
            if spec.packages is not None or package not in named
        )

    shards = dict(layout)
    for name, units in layout:
        if name in dict(unit_shards):
            continue
        for package, unit in units.items():
            moved = [target for target in unit if target.split(":")[0] in ("lib", "bin")]
            if moved:
                shards[unit_shard(package)].setdefault(package, []).extend(moved)
            units[package] = [target for target in unit if target not in moved]
    binaries = {}
    for shard, units in layout:
        for package, unit in units.items():
            for target in unit:
                if target.split(":")[0] in ("lib", "bin"):
                    key = (package, binary_name(target))
                    if binaries.setdefault(key, shard) != shard:
                        raise ValueError(f"{package}'s {key[1]} test binary is split between shards")
    return layout


TEST_KINDS = ("lib", "bin", "test", "bench", "example-test")


def binary_name(target):
    """The file name stem of a test target's binary: its crate name."""
    return target.split(":", 1)[1].replace("-", "_")


def affected(workspace, changed, full_reason=None):
    """The packages and jobs that changed paths reach, with any reasons for a full plan."""
    reasons = []
    if full_reason:
        reasons.append(full_reason)
    if not changed and not reasons:
        reasons.append("the diff is empty")
    direct, jobs = set(), {"lint"}
    for status, path in changed:
        jobs.update(job for job, inputs in JOB_INPUTS.items() if matches(path, inputs))
        if status != "A" and status != "M":
            reasons.append(f"{path}: status {status}")
        elif matches(path, DOCUMENTATION):
            pass
        elif matches(path, FULL):
            reasons.append(f"{path}: changes every build")
        elif (owner := workspace.owner(path)) is not None:
            direct.add(owner)
        elif area := next((area for area in AREAS if path.startswith(area[0])), None):
            direct |= workspace.mentions(area[1])
            jobs |= set(area[2])
        else:
            reasons.append(f"{path}: no rule says what reads it")
    full = bool(reasons)
    packages = set(workspace.dirs) if full else workspace.closure(direct)
    for job, readers in JOBS.items():
        if isinstance(readers, str) and readers != "*":
            readers = workspace.path_dependencies(readers)
        if full or readers is None or (readers == "*" and packages):
            jobs.add(job)
        elif readers != "*" and packages & set(readers):
            jobs.add(job)
    # --no-deps cannot describe the source graph behind a Cargo override or
    # a local package outside the workspace.
    if "lake" not in jobs and (
        workspace.cargo_overrides
        or workspace.dependency_paths(JOBS["lake"]) - workspace.by_dir.keys()
    ):
        jobs.add("lake")
    return packages, jobs, reasons


def plan(workspace, changed, full_reason=None):
    """The plan for `changed`: (status, path) pairs from the Git diff."""
    packages, jobs, reasons = affected(workspace, changed, full_reason)
    shards = []
    runnable = workspace.runnable()
    layout = shard_layout(workspace)
    known = [
        {"package": package, "target": target}
        for _, units in layout
        for package, unit in sorted(units.items())
        for target in unit
        if target in runnable[package] and target.split(":")[0] in TEST_KINDS
    ]
    for index, (name, units) in enumerate(layout):
        tests = [
            {"package": package, "target": target}
            for package, unit in sorted(units.items())
            if package in packages
            for target in unit
            if target in runnable[package] and target.split(":")[0] in TEST_KINDS
        ]
        last = index == len(layout) - 1
        doc = last and any("doc" in workspace.targets[package] for package in packages)
        examples = last and any(
            target.startswith("example:")
            for package in packages
            for target in workspace.targets[package]
        )
        variants = sorted(packages & set(VARIANTS)) if name == VARIANT_SHARD else []
        if tests or doc or examples or variants:
            shards.append(
                {
                    "name": name,
                    "proofs": any(test["package"] in PROOF_READERS for test in tests),
                    "tests": tests,
                    "doc": doc,
                    "examples": examples,
                    "variants": variants,
                }
            )
    if shards:
        jobs.add("rust")
    return {
        "version": VERSION,
        "full": bool(reasons),
        "reasons": reasons,
        "packages": sorted(packages),
        "proofs": bool(packages & set(PROOF_READERS)),
        "jobs": sorted(jobs),
        "shards": shards,
        "known": known,
    }


def diff(base, head, root=ROOT):
    """(status, path) pairs from the merge base of `base` and `head` to
    `head`, without rename detection. A mode change has status `mode`."""
    output = subprocess.run(
        ["git", "diff", "--no-renames", "--raw", "-z", f"{base}...{head}", "--"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.split("\0")
    pairs = []
    for meta, path in zip(output[0::2], output[1::2]):
        old_mode, new_mode, _, _, status = meta.lstrip(":").split()
        if {old_mode, new_mode} & {"120000", "160000"}:
            status = "link or submodule"
        elif status == "M" and old_mode != new_mode:
            status = "mode"
        pairs.append((status, path))
    return pairs


def load_workspace():
    metadata = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--locked", "--format-version", "1"],
        cwd=ROOT,
        capture_output=True,
        check=True,
    ).stdout
    data = json.loads(metadata)
    members = set(data["workspace_members"])
    root = Path(data["workspace_root"])
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    return Workspace(
        [package for package in data["packages"] if package["id"] in members],
        root,
        cargo_overrides=bool(
            manifest.get("patch") or manifest.get("replace")
            or (root / ".cargo/config").exists() or (root / ".cargo/config.toml").exists()
        ),
    )


def dep_info_sources(files, root):
    """Checkout paths in rustc's Makefile-format dependency lists."""
    sources = set()
    for file in files:
        for line in file.read_text(encoding="utf-8").splitlines():
            if line.startswith("#") or ": " not in line:
                continue
            for word in re.findall(r"(?:\\ |[^ ])+", line.split(": ", 1)[1]):
                source = Path(os.path.abspath(root / word.replace(r"\ ", " ")))
                if source.is_relative_to(root) and not source.is_relative_to(root / "target"):
                    sources.add(source.relative_to(root).as_posix())
                    resolved = source.resolve()
                    if resolved.is_relative_to(root) and not resolved.is_relative_to(root / "target"):
                        sources.add(resolved.relative_to(root).as_posix())
    return sources


def check_dep_info(workspace, job, since):
    """Report rustc inputs from this build that would skip the job."""
    root = workspace.root
    start = since.stat().st_mtime_ns
    fresh = [
        file
        for profile in ("debug", "release")
        for pattern in ("deps/*.d", "build/*/*.d")
        for file in (root / "target" / profile).glob(pattern)
        if file.stat().st_mtime_ns >= start
    ]
    if not fresh:
        print("::error::no dep-info files from this build")
        return 1
    sources = dep_info_sources(fresh, root)
    missed = [path for path in sorted(sources) if job not in affected(workspace, [("M", path)])[1]]
    for path in missed:
        print(f"::error::{job} read {path}, but a change to it would skip the job")
    print(f"{job}: checked {len(sources)} checkout paths in {len(fresh)} dep-info files")
    return bool(missed)


def check_plan(value):
    """Raise ValueError unless `value` is a well-formed plan."""
    if not isinstance(value, dict) or value.get("version") != VERSION:
        raise ValueError(f"expected a version {VERSION} plan")
    if not isinstance(value.get("full"), bool):
        raise ValueError("the plan does not say whether it is full")
    jobs = value.get("jobs")
    if not isinstance(jobs, list) or "lint" not in jobs:
        raise ValueError("the plan lists no lint job")
    unknown = set(jobs) - set(JOBS) - {"rust"}
    if unknown:
        raise ValueError(f"the plan lists unknown jobs: {sorted(unknown)}")
    shards = value.get("shards")
    if not isinstance(shards, list) or ("rust" in jobs) != bool(shards):
        raise ValueError("the plan's Rust job and shards disagree")
    names = [shard.get("name") for shard in shards]
    if len(set(names)) != len(names) or not all(isinstance(name, str) for name in names):
        raise ValueError("shard names must be distinct strings")
    known = value.get("known")
    if not isinstance(known, list) or not all(
        isinstance(test, dict) and isinstance(test.get("package"), str) and isinstance(test.get("target"), str)
        for test in known
    ):
        raise ValueError("the plan lists no known test binaries")
    known_keys = {(test["package"], test["target"]) for test in known}
    for shard in shards:
        tests = shard.get("tests")
        if not isinstance(tests, list) or not all(
            isinstance(test, dict)
            and isinstance(test.get("package"), str)
            and isinstance(test.get("target"), str)
            and test["target"].split(":")[0] in TEST_KINDS
            for test in tests
        ):
            raise ValueError(f"shard {shard['name']} lists malformed tests")
        if not {(test["package"], test["target"]) for test in tests} <= known_keys:
            raise ValueError(f"shard {shard['name']} runs test binaries the layout does not know")
        if not all(isinstance(shard.get(key), bool) for key in ("proofs", "doc", "examples")):
            raise ValueError(f"shard {shard['name']} lacks its proofs, doc or examples flag")
        variants = shard.get("variants")
        if not isinstance(variants, list) or not set(variants) <= set(VARIANTS):
            raise ValueError(f"shard {shard['name']} lists unknown feature variants")
        if not (tests or shard["doc"] or shard["examples"] or variants):
            raise ValueError(f"shard {shard['name']} runs nothing")
    if value["full"]:
        everything = set(JOBS) | {"rust"}
        if set(jobs) != everything or names != [name for name, _ in SHARDS]:
            raise ValueError("a full plan must run every job and shard")
        planned = [(t["package"], t["target"]) for shard in shards for t in shard["tests"]]
        if len(planned) != len(set(planned)) or set(planned) != known_keys:
            raise ValueError("a full plan must run each known test binary once")
        if not (shards[-1]["doc"] and shards[-1]["examples"]):
            raise ValueError("a full plan must run the doctests and build the examples")
        present = set(VARIANTS) & set(value.get("packages", []))
        if sorted(v for shard in shards for v in shard["variants"]) != sorted(present):
            raise ValueError("a full plan must test every feature variant once")


def verdict(plan_text, needs, event):
    """Problems with CI's results, given the plan, the `needs` context and the
    event that started the run."""
    try:
        value = json.loads(plan_text)
        check_plan(value)
    except (TypeError, ValueError) as error:
        return [f"invalid plan: {error}"]
    problems = []
    if event != "pull_request" and not value["full"]:
        problems.append(f"a {event} must run everything, but the plan is partial")
    if needs.get("plan", {}).get("result") != "success":
        problems.append("the plan job did not succeed")
    for job in sorted(set(JOBS) | {"rust"}):
        result = needs.get(job, {}).get("result")
        wanted = "success" if job in value["jobs"] else "skipped"
        if result != wanted:
            problems.append(f"{job}: expected {wanted}, got {result}")
    return problems


def write_outputs(value, path):
    with open(path, "a", encoding="utf-8") as output:
        output.write(f"plan={json.dumps(value, separators=(',', ':'))}\n")
        output.write(f"shards={json.dumps([shard['name'] for shard in value['shards']])}\n")
        for job in sorted(set(JOBS) | {"rust"}):
            output.write(f"{job}={'true' if job in value['jobs'] else 'false'}\n")


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    make = commands.add_parser("plan", help="print the plan for a change")
    source = make.add_mutually_exclusive_group(required=True)
    source.add_argument("--base", help="the commit the change applies to")
    source.add_argument("--full", metavar="REASON", help="plan everything")
    make.add_argument("--head", default="HEAD", help="the changed commit (default HEAD)")
    make.add_argument("--github-output", help="also write GitHub step outputs here")
    check = commands.add_parser("verdict", help="check job results against a plan")
    check.add_argument("--plan", required=True, help="the plan JSON text")
    check.add_argument("--needs", required=True, help="the `needs` context as JSON")
    check.add_argument("--event", required=True, help="the event that started the run")
    dep_info = commands.add_parser("check-dep-info", help="check the inputs rustc read for a job")
    dep_info.add_argument("job", choices=JOB_INPUTS)
    dep_info.add_argument("--since", required=True, type=Path, help="file marking the start of the build")
    args = parser.parse_args(argv)

    if args.command == "verdict":
        try:
            needs = json.loads(args.needs)
        except ValueError as error:
            needs, problems = {}, [f"invalid job results: {error}"]
        else:
            problems = verdict(args.plan, needs, args.event)
        for problem in problems:
            print(f"::error::{problem}")
        if not problems:
            print("every planned job succeeded and every other job was skipped")
        return 1 if problems else 0

    workspace = load_workspace()
    if args.command == "check-dep-info":
        return check_dep_info(workspace, args.job, args.since)
    changed, reason = [], args.full
    if args.base is not None:
        try:
            changed = diff(args.base, args.head)
        except subprocess.CalledProcessError as error:
            reason = f"no diff from {args.base} to {args.head}: {error.stderr.strip()}"
        except UnicodeDecodeError:
            reason = "the diff contains a filename that is not UTF-8"
    value = plan(workspace, changed, reason)
    check_plan(value)
    json.dump(value, sys.stdout, indent=2)
    print()
    if args.github_output:
        write_outputs(value, args.github_output)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
