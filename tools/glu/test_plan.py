"""Regression cases for the CI planner, on a small workspace and on this one."""

import contextlib
import fnmatch
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

import plan
from plan import Workspace

ROOT = plan.ROOT


def package(name, directory, deps=(), targets=None, features=None, *, root=Path("/repo")):
    targets = targets or [("lib", name.replace("-", "_"))]
    return {
        "name": name,
        "manifest_path": str(root / directory / "Cargo.toml"),
        "dependencies": [
            {"name": dep, "path": str(root / path), "features": list(wanted), "uses_default_features": True}
            for dep, path, *wanted in deps
        ],
        "features": features or {},
        "targets": [
            {
                "kind": [kind],
                "name": target,
                "test": kind != "example",
                "doctest": kind == "lib",
                **({"required-features": list(rest[0])} if rest else {}),
            }
            for kind, target, *rest in targets
        ],
    }


def small(mentions=None):
    """A workspace of the shard layout's named packages, plus a few others."""
    named = {
        "covalence-math-hol": (
            "crates/math/hol",
            [("covalence-kernel", "crates/kernel")],
            [("lib", "covalence_math_hol"), ("example", "pin"), ("test", "nat_iter"),
             ("test", "nat_recursion"), ("test", "nat_arithmetic"), ("test", "library")],
        ),
        "covalence-wasm-runtime": (
            "crates/wasm/runtime",
            [("covalence-math-hol", "crates/math/hol")],
            [("lib", "covalence_wasm_runtime"), ("test", "components"), ("test", "hol"),
             ("test", "totalized"), ("test", "datatypes")],
        ),
        "covalence-kernel": ("crates/kernel", [("covalence-lib-error", "crates/lib/error")], None),
        "covalence-app-algebra": (
            "crates/app/algebra",
            [("covalence-wasm-runtime", "crates/wasm/runtime")],
            [("lib", "covalence_app_algebra"), ("bin", "covalence-app-algebra"), ("test", "lists")],
        ),
        "covalence-math-bytes": ("crates/math/bytes", [], None),
        "covalence-math-list": ("crates/math/list", [], None),
        "covalence-math-nat": ("crates/math/nat", [], None),
        "covalence-proof-wasm": ("crates/proof/wasm", [], None),
        "covalence-tcb-kernel": ("crates/tcb/kernel", [], None),
        "covalence-lib-error": ("crates/lib/error", [], None),
        "covalence-cas-workspace": (
            "crates/cas/workspace",
            [("covalence-lib-error", "crates/lib/error")],
            [("lib", "covalence_cas_workspace"), ("test", "apply")],
        ),
        "covalence-cas-kv": ("crates/cas/kv", [], [("lib", "covalence_cas_kv"), ("test", "kv")]),
        "covalence-python": ("crates/python", [("covalence-cas-kv", "crates/cas/kv")], None),
        "covalence-js": ("crates/js", [], None),
        "covalence-git-object": ("crates/git/object", [], None),
        "covalence-lean-cache": ("crates/lean/cache", [("covalence-cas-kv", "crates/cas/kv")], None),
    }
    packages = []
    for name, (directory, deps, targets) in named.items():
        kwargs = {"targets": targets} if targets else {}
        packages.append(package(name, directory, deps, **kwargs))
    return Workspace(packages, "/repo", mentions or (lambda texts: set()))


def modified(*paths):
    return [("M", path) for path in paths]


def tests_of(value, shard):
    return [
        (test["package"], test["target"])
        for found in value["shards"]
        if found["name"] == shard
        for test in found["tests"]
    ]


class Small(unittest.TestCase):
    """Cases on `small()`, whose Milawa job reads the error package."""

    def setUp(self):
        self._jobs = plan.JOBS
        plan.JOBS = {**plan.JOBS, "milawa": ("covalence-lib-error",)}

    def tearDown(self):
        plan.JOBS = self._jobs


class Plans(Small):
    def shard_names(self, value):
        return [shard["name"] for shard in value["shards"]]

    def test_a_leaf_package_selects_itself_and_its_shards(self):
        value = plan.plan(small(), modified("crates/git/object/src/lib.rs"))
        self.assertFalse(value["full"])
        self.assertEqual(value["packages"], ["covalence-git-object"])
        self.assertEqual(value["jobs"], ["build", "doc", "lint", "rust"])
        self.assertEqual(self.shard_names(value), ["units", "rest"])
        self.assertEqual(tests_of(value, "units"), [("covalence-git-object", "lib:covalence_git_object")])
        rest = value["shards"][-1]
        self.assertEqual((rest["tests"], rest["doc"], rest["examples"], rest["variants"]), ([], True, False, []))
        plan.check_plan(value)

    def test_a_library_selects_every_dependent(self):
        value = plan.plan(small(), modified("crates/kernel/src/lib.rs"))
        self.assertEqual(
            value["packages"],
            ["covalence-app-algebra", "covalence-kernel", "covalence-math-hol", "covalence-wasm-runtime"],
        )
        self.assertEqual(
            self.shard_names(value),
            ["hol-iter", "hol-recursion", "hol-arithmetic", "wasm-components", "wasm-hol",
             "units-wasm", "units", "rest"],
        )
        self.assertTrue(value["proofs"])
        proofs = {shard["name"]: shard["proofs"] for shard in value["shards"]}
        self.assertFalse(proofs["hol-iter"])
        self.assertTrue(proofs["wasm-hol"])
        self.assertTrue(proofs["units-wasm"])
        self.assertFalse(proofs["units"])
        self.assertTrue(value["shards"][-1]["examples"])

    def test_bindings_jobs_follow_their_packages(self):
        value = plan.plan(small(), modified("crates/cas/kv/src/lib.rs"))
        variants = next(shard for shard in value["shards"] if shard["name"] == plan.VARIANT_SHARD)
        self.assertEqual((variants["tests"], variants["variants"]), ([], ["covalence-cas-kv"]))
        self.assertIn("python", value["jobs"])
        self.assertNotIn("js", value["jobs"])
        self.assertEqual(plan.plan(small(), modified("crates/js/package.json"))["packages"], ["covalence-js"])

    def test_external_jobs_follow_their_packages_and_areas(self):
        value = plan.plan(small(), modified("crates/lib/error/src/lib.rs"))
        self.assertIn("milawa", value["jobs"])
        self.assertIn("replay", value["jobs"])
        value = plan.plan(small(), modified("prototypes/milawa-corpus/src/main.rs"))
        self.assertEqual(value["jobs"], ["lint", "milawa"])
        self.assertEqual(value["packages"], [])

    def test_lake_runs_when_cargo_metadata_cannot_map_its_dependencies(self):
        workspace = small()
        workspace.deps["covalence-cas-kv"].add("/repo/other/local-dependency")
        value = plan.plan(workspace, modified("docs/guide.md"))
        self.assertEqual(value["jobs"], ["lake", "lint"])

    def test_areas_select_the_packages_that_mention_them(self):
        seen = []

        def mentions(texts):
            seen.append(texts)
            return {"covalence-wasm-runtime"}

        value = plan.plan(small(mentions), modified("proofs/hol/theorems.json"))
        self.assertEqual(seen, [("proofs/",)])
        self.assertEqual(value["packages"], ["covalence-app-algebra", "covalence-wasm-runtime"])
        self.assertFalse(value["full"])

    def test_documentation_needs_only_lint(self):
        value = plan.plan(
            small(),
            modified("README.md", "CHANGELOG.md", ".github/ISSUE_TEMPLATE/bug.yml", "docs/python/index.rst"),
        )
        self.assertFalse(value["full"])
        self.assertEqual(value["jobs"], ["lint"])
        self.assertEqual(value["shards"], [])
        plan.check_plan(value)

    def test_unknown_inputs_run_everything(self):
        for changed in [
            modified("Cargo.lock"),
            modified("Cargo.toml"),
            modified("crates/kernel/Cargo.toml"),
            modified("rust-toolchain.toml"),
            modified("flake.lock"),
            modified(".github/workflows/ci.yml"),
            modified(".github/actions/x/action.yml"),
            modified("tools/glu/plan.py"),
            modified("bin/glu"),
            modified("vendor/fuser/src/lib.rs"),
            modified(".gitignore"),
            modified(".envrc"),
            modified("new-top-level-file"),
            modified("prototypes/new/thing.rs"),
            [("D", "crates/kernel/src/old.rs")],
            [("T", "crates/kernel/src/link.rs")],
            [("R100", "crates/kernel/src/a.rs")],
            [("mode", "crates/kernel/src/lib.rs")],
            [],
        ]:
            with self.subTest(changed=changed):
                value = plan.plan(small(), changed)
                self.assertTrue(value["full"])
                self.assertTrue(value["reasons"])
                self.assertEqual(set(value["jobs"]), set(plan.JOBS) | {"rust"})
                self.assertEqual(len(value["packages"]), len(small().dirs))
                plan.check_plan(value)

    def test_a_requested_full_run_keeps_its_reason(self):
        value = plan.plan(small(), modified("crates/git/object/src/lib.rs"), "push to main")
        self.assertTrue(value["full"])
        self.assertEqual(value["reasons"], ["push to main"])

    def test_shards_partition_test_binaries(self):
        value = plan.plan(small(), [], "push")
        self.assertEqual(tests_of(value, "hol-iter"), [("covalence-math-hol", "test:nat_iter")])
        self.assertEqual(
            tests_of(value, "hol-arithmetic"),
            [("covalence-math-hol", "test:library"), ("covalence-math-hol", "test:nat_arithmetic")],
        )
        self.assertEqual(tests_of(value, "wasm-hol"), [
            ("covalence-wasm-runtime", "test:datatypes"),
            ("covalence-wasm-runtime", "test:hol"),
            ("covalence-wasm-runtime", "test:totalized"),
        ])
        wasm = tests_of(value, "units-wasm")
        self.assertIn(("covalence-app-algebra", "lib:covalence_app_algebra"), wasm)
        self.assertIn(("covalence-app-algebra", "bin:covalence-app-algebra"), wasm)
        self.assertIn(("covalence-wasm-runtime", "lib:covalence_wasm_runtime"), wasm)
        self.assertIn(("covalence-math-hol", "lib:covalence_math_hol"), tests_of(value, "units"))
        self.assertEqual(tests_of(value, "cas-fs"), [("covalence-cas-workspace", "test:apply")])
        everything = [test for shard in value["shards"] for test in shard["tests"]]
        self.assertEqual(len(everything), len({(t["package"], t["target"]) for t in everything}))
        self.assertTrue(value["shards"][-1]["doc"] and value["shards"][-1]["examples"])

    def test_every_plan_knows_the_whole_layout(self):
        full = plan.plan(small(), [], "push")
        targeted = plan.plan(small(), modified("crates/git/object/src/lib.rs"))
        self.assertEqual(targeted["known"], full["known"])
        planned = sorted((t["package"], t["target"]) for s in full["shards"] for t in s["tests"])
        self.assertEqual(planned, sorted((t["package"], t["target"]) for t in full["known"]))
        lib_and_bin = [t["target"] for t in full["known"] if t["package"] == "covalence-app-algebra"]
        self.assertIn("lib:covalence_app_algebra", lib_and_bin)
        self.assertIn("bin:covalence-app-algebra", lib_and_bin)

    def test_targets_need_their_required_features(self):
        def workspace(**wanted):
            return Workspace(
                [
                    package(
                        "covalence-lib-a",
                        "crates/lib/a",
                        targets=[("lib", "a"), ("test", "gated", ["extra"]), ("test", "plain")],
                        features={"default": wanted.get("default", []), "extra": [], "more": ["extra"]},
                    ),
                    package("covalence-lib-b", "crates/lib/b", deps=[("covalence-lib-a", "crates/lib/a", *wanted.get("asks", []))]),
                ],
                "/repo",
                lambda texts: set(),
            )

        self.assertEqual(workspace().runnable()["covalence-lib-a"], ["doc", "lib:a", "test:plain"])
        self.assertIn("test:gated", workspace(default=["more"]).runnable()["covalence-lib-a"])
        self.assertIn("test:gated", workspace(asks=["extra"]).runnable()["covalence-lib-a"])

    def test_stale_shards_fail(self):
        original = plan.SHARDS
        try:
            plan.SHARDS = (("a", {"covalence-math-hol": ("test:gone",)}),) + original
            with self.assertRaisesRegex(ValueError, "no target test:gone"):
                plan.shard_layout(small())
            plan.SHARDS = (("a", {"covalence-gone": None}),) + original
            with self.assertRaisesRegex(ValueError, "unknown package"):
                plan.shard_layout(small())
            plan.SHARDS = (("a", {"covalence-math-hol": ("test:nat_iter",)}), *original[-5:])
            with self.assertRaisesRegex(ValueError, "exactly one shard takes its rest"):
                plan.shard_layout(small())
        finally:
            plan.SHARDS = original


class Diffs(unittest.TestCase):
    def test_mode_changes_are_reported(self):
        with tempfile.TemporaryDirectory() as directory:
            def git(*args):
                subprocess.run(
                    ["git", "-c", "user.name=t", "-c", "user.email=t@t", *args],
                    cwd=directory, check=True, capture_output=True,
                )

            git("init", "-q")
            path = Path(directory, "crates/a/src/lib.rs")
            path.parent.mkdir(parents=True)
            path.write_text("fn a() {}\n")
            git("add", ".")
            git("commit", "-qm", "a")
            path.chmod(0o755)
            git("commit", "-qam", "mode")
            self.assertEqual(plan.diff("HEAD^", "HEAD", directory), [("mode", "crates/a/src/lib.rs")])
            path.write_text("fn b() {}\n")
            git("commit", "-qam", "edit")
            self.assertEqual(plan.diff("HEAD^", "HEAD", directory), [("M", "crates/a/src/lib.rs")])

            Path(directory, "link.md").symlink_to("crates/a/src/lib.rs")
            git("add", "link.md")
            commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=directory, text=True).strip()
            git("update-index", "--add", "--cacheinfo", f"160000,{commit},submodule")
            git("commit", "-qm", "add special paths")
            self.assertEqual(
                plan.diff("HEAD^", "HEAD", directory),
                [("link or submodule", "link.md"), ("link or submodule", "submodule")],
            )
            link = Path(directory, "link.md")
            link.unlink()
            link.symlink_to("submodule")
            git("add", "link.md")
            git("commit", "-qm", "change link target")
            self.assertEqual(plan.diff("HEAD^", "HEAD", directory), [("link or submodule", "link.md")])


class DepInfo(Small):
    def test_only_fresh_checkout_reads_must_be_planned(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            workspace = Workspace(
                [package("covalence-lean-cache", "crates/lean/cache", root=root)],
                root,
            )
            deps = root / "target/debug/deps"
            deps.mkdir(parents=True)
            old = deps / "restored.d"
            old.write_text("old: docs/old.md\n")
            os.utime(old, (1, 1))
            start = root / "start"
            start.touch()
            fresh = deps / "current.d"
            fresh.write_text(
                "current: crates/lean/cache/src/lib.rs /tmp/registry/source.rs target/debug/generated.rs\n"
                f"current: {root}/crates/lib/other/../../lean/cache/src/lib.rs\n"
            )
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(plan.check_dep_info(workspace, "lake", start), 0)
            fresh.write_text(r"current: crates/lean/cache/src/lib.rs docs/a\ file.md" + "\n")
            with contextlib.redirect_stdout(io.StringIO()) as output:
                self.assertEqual(plan.check_dep_info(workspace, "lake", start), 1)
            self.assertIn("lake read docs/a file.md", output.getvalue())


class Verdicts(Small):
    def needs(self, value, **override):
        needs = {"plan": {"result": "success"}}
        for job in set(plan.JOBS) | {"rust"}:
            needs[job] = {"result": "success" if job in value["jobs"] else "skipped"}
        for job, result in override.items():
            needs[job] = {"result": result}
        return needs

    def test_planned_jobs_must_succeed_and_others_skip(self):
        value = plan.plan(small(), modified("crates/git/object/src/lib.rs"))
        text = json.dumps(value)
        self.assertEqual(plan.verdict(text, self.needs(value), "pull_request"), [])
        for job, result in [
            ("rust", "failure"),
            ("rust", "cancelled"),
            ("rust", "skipped"),
            ("lint", "skipped"),
            ("python", "success"),
            ("lake", "success"),
            ("plan", "failure"),
        ]:
            with self.subTest(job=job, result=result):
                self.assertTrue(plan.verdict(text, self.needs(value, **{job: result}), "pull_request"))
        needs = self.needs(value)
        del needs["doc"]
        self.assertTrue(plan.verdict(text, needs, "pull_request"))

        targeted = plan.plan(small(), modified("crates/lean/cache/src/lib.rs"))
        for result in ("failure", "skipped", "cancelled"):
            self.assertTrue(plan.verdict(
                json.dumps(targeted), self.needs(targeted, lake=result), "pull_request"
            ))

    def test_only_pull_requests_may_plan_partly(self):
        value = plan.plan(small(), modified("crates/git/object/src/lib.rs"))
        for event in ["push", "workflow_dispatch", "merge_group", "schedule"]:
            with self.subTest(event=event):
                self.assertTrue(plan.verdict(json.dumps(value), self.needs(value), event))
        full = plan.plan(small(), [], "push")
        self.assertEqual(plan.verdict(json.dumps(full), self.needs(full), "push"), [])

    def test_missing_or_invalid_plans_fail(self):
        value = plan.plan(small(), modified("crates/git/object/src/lib.rs"))
        needs = self.needs(value)
        full = plan.plan(small(), [], "push")
        dropped = dict(full, shards=full["shards"][:-1])
        no_doc = dict(full, shards=full["shards"][:-1] + [dict(full["shards"][-1], doc=False)])
        bad_test = dict(value, shards=[dict(value["shards"][0], tests=[{"package": "x", "target": "doc"}])])
        stranger = dict(value, shards=[dict(value["shards"][0], tests=[{"package": "x", "target": "test:y"}])])
        unknown = dict(value, known=[])
        twice = dict(full, shards=[dict(s, tests=s["tests"] * 2) for s in full["shards"]])
        short = dict(full, known=full["known"] + [{"package": "x", "target": "test:y"}])
        for text in ["", "null", "{}", json.dumps(dict(value, version=1)),
                     json.dumps(dict(value, jobs=["lint", "rust"], shards=[])),
                     json.dumps(dict(value, jobs=value["jobs"] + ["deploy"])),
                     json.dumps(dropped), json.dumps(no_doc), json.dumps(bad_test),
                     json.dumps(stranger), json.dumps(unknown), json.dumps(twice), json.dumps(short)]:
            with self.subTest(text=text[:60]):
                self.assertTrue(plan.verdict(text, needs, "pull_request"))

    def test_the_command_fails_closed(self):
        value = plan.plan(small(), [], "push")
        args = ["verdict", "--event", "push", "--plan", json.dumps(value), "--needs"]
        with contextlib.redirect_stdout(io.StringIO()) as output:
            self.assertEqual(plan.main(args + [json.dumps(self.needs(value))]), 0)
            self.assertEqual(plan.main(args + ["not json"]), 1)
            self.assertEqual(plan.main(args + ["{}"]), 1)
        self.assertIn("::error::lint: expected success, got None", output.getvalue())


LITERAL = re.compile(r"""["']([^"'\s]*/[^"'\s]*)["']""")
RUST_PATH_READ = re.compile(r"CARGO_MANIFEST_DIR|include_(?:str|bytes)!")
# A Cargo package selection, or a manifest, on a job's command line.
SELECTION: re.Pattern[str] = re.compile(r"(?:-p|--package|--manifest-path)[ =](\S+)")


def braces(word: str) -> list[str]:
    """`word` with its first `{a,b}` group expanded, recursively."""
    match = re.search(r"\{([^{}]*,[^{}]*)\}", word)
    if not match:
        return [word]
    head, tail = word[: match.start()], word[match.end():]
    return [out for part in match.group(1).split(",") for out in braces(head + part + tail)]


def workflow_jobs(path: str) -> dict[str, str]:
    """Each job of the workflow at `path`, by id, as the text of its block."""
    text = (ROOT / path).read_text()
    body = text[text.index("\njobs:\n"):]
    starts = list(re.finditer(r"^  ([a-z][a-z0-9-]*):\n", body, re.M))
    return {
        match.group(1): body[match.start(): starts[i + 1].start() if i + 1 < len(starts) else len(body)]
        for i, match in enumerate(starts)
    }


class ThisWorkspace(unittest.TestCase):
    workspace: plan.Workspace
    files: list[str]
    tracked: set[str]
    dirs: set[str]

    @classmethod
    def setUpClass(cls):
        cls.workspace = plan.load_workspace()
        cls.files = subprocess.run(
            ["git", "ls-files", "-z"], cwd=ROOT, capture_output=True, text=True, check=True
        ).stdout.split("\0")
        cls.tracked = set(cls.files)
        cls.dirs = {str(Path(path).parent.as_posix()) for path in cls.files}
        while True:
            parents = {str(Path(path).parent.as_posix()) for path in cls.dirs} - cls.dirs
            if not parents:
                break
            cls.dirs |= parents

    def exists(self, path):
        return path in self.tracked or path in self.dirs

    def reads(self):
        """(reader package, repository path) for path literals that leave the package."""
        found = set()
        for path in self.files:
            reader = self.workspace.owner(path)
            # The planner's shard patterns and this file's small workspace name
            # package paths that neither reads.
            if reader is None or path in ("tools/glu/plan.py", "tools/glu/test_plan.py"):
                continue
            try:
                text = (ROOT / path).read_text(encoding="utf-8")
            except (UnicodeDecodeError, FileNotFoundError, IsADirectoryError):
                continue
            home = self.workspace.dirs[reader]
            for literal in LITERAL.findall(text):
                literal = literal.split("{")[0].rstrip("/")
                if literal.startswith("/") and not literal.startswith("/.."):
                    literal = literal[1:] if not literal.startswith("//") else literal
                literal = literal.lstrip("/")
                if not literal.strip("./"):
                    continue  # only parent directories, such as "../..", name no file
                resolved = set()
                for base in (str(Path(path).parent), home, "."):
                    candidate = os.path.normpath(os.path.join(base, literal))
                    if not candidate.startswith("..") and self.exists(candidate):
                        resolved.add(Path(candidate).as_posix())
                if not resolved or any(
                    r == home or r.startswith(home + "/") for r in resolved
                ):
                    continue
                found |= {(reader, r) for r in resolved}
        return found

    def test_reads_outside_a_package_are_planned(self):
        undeclared = []
        packages = set(self.workspace.dirs.values())
        for reader, path in sorted(self.reads()):
            if path in self.dirs and path not in packages and any(
                d.startswith(path + "/") for d in packages
            ):
                continue  # a directory of packages, such as crates/lean/translate
            owner = self.workspace.owner(path)
            if owner is not None:
                if reader in self.workspace.closure({owner}):
                    continue
                # A directory above packages, such as crates/cas.
            elif plan.matches(path, plan.DOCUMENTATION):
                undeclared.append((reader, path, "reads a file planned as documentation"))
                continue
            elif plan.matches(path, plan.FULL) or path in (".", ""):
                continue
            area = next((a for a in plan.AREAS if (path + "/").startswith(a[0])), None)
            if owner is None and area is None:
                continue  # unplanned paths run everything
            if area is not None and reader in self.workspace.mentions(area[1]):
                continue
            undeclared.append((reader, path, f"is not a dependent of {owner}"))
        self.assertEqual(undeclared, [])

    def test_shards_cover_every_test_binary_once(self):
        full = plan.plan(self.workspace, [], "push")
        planned = [(t["package"], t["target"]) for shard in full["shards"] for t in shard["tests"]]
        self.assertEqual(len(planned), len(set(planned)))
        runnable = self.workspace.runnable()
        expected = {
            (package, target)
            for package, targets in runnable.items()
            for target in targets
            if target.split(":")[0] in plan.TEST_KINDS
        }
        self.assertEqual(set(planned), expected)
        self.assertEqual([shard["name"] for shard in full["shards"]], [name for name, _ in plan.SHARDS])
        names = {name for name, spec in plan.SHARDS if isinstance(spec, plan.Units)}
        units = [t for shard in full["shards"] if shard["name"] in names for t in shard["tests"]]
        self.assertEqual({t["target"].split(":")[0] for t in units}, {"lib", "bin"})
        others = [t for shard in full["shards"] if shard["name"] not in names for t in shard["tests"]]
        self.assertFalse([t for t in others if t["target"].split(":")[0] in ("lib", "bin")])

    def test_glu_tests_the_planned_feature_variants(self):
        main = (ROOT / "tools/glu/src/main.rs").read_text()
        listed = main[main.index("const VARIANTS"):].split("];", 1)[0]
        self.assertEqual(sorted(re.findall(r'"([a-z0-9-]+)"', listed)), sorted(plan.VARIANTS))
        tested = main[main.index("fn test_variants"):].split("\n}\n", 1)[0]
        self.assertEqual(sorted(re.findall(r'selected\("([a-z0-9-]+)"\)', tested)), sorted(plan.VARIANTS))
        full = plan.plan(self.workspace, [], "push")
        shards = {shard["name"]: shard["variants"] for shard in full["shards"]}
        self.assertEqual(shards[plan.VARIANT_SHARD], sorted(plan.VARIANTS))

    def test_proof_readers_are_listed(self):
        readers = self.workspace.mentions(("target/glu/",)) - set(plan.PROOF_WRITERS)
        # The Python and JavaScript jobs build what their tests read.
        self.assertLessEqual(readers, set(plan.PROOF_READERS) | {"covalence-python", "covalence-js"})

    def test_named_packages_exist(self):
        for job, readers in plan.JOBS.items():
            if isinstance(readers, tuple):
                self.assertLessEqual(set(readers), set(self.workspace.dirs), job)
        self.assertLessEqual(set(plan.PROOF_READERS), set(self.workspace.dirs))
        script = (ROOT / "prototypes/cas-provider-laws/replay/workspace_vectors/run.sh").read_text()
        self.assertEqual(re.findall(r"-p (\S+)", script), list(plan.JOBS["replay"]))
        self.assertIn("covalence-cas-prolly", self.workspace.path_dependencies(plan.JOBS["milawa"]))

    def job_text(self, job: str) -> str:
        """A ci.yml job's steps, with the reusable workflow and the repository
        scripts that they run. A script's `$here` reads as its directory."""
        text: str = workflow_jobs(".github/workflows/ci.yml")[job]
        for called in re.findall(r"uses: \./(\.github/workflows/\S+)", text):
            text += "".join(workflow_jobs(called).values())
        for script in re.findall(r"[\w./-]+\.sh\b", text):
            if script in self.tracked:
                here = str(Path(script).parent)
                text += re.sub(r"\$\{?here\b\}?", here, (ROOT / script).read_text())
        return text

    def requirements(self, job: str) -> tuple[set[str], set[str]]:
        """The packages a job builds or tests, with their dependencies, and
        the tracked files its steps name."""
        text = self.job_text(job)
        packages: set[str] = set()
        for command in re.findall(r"\bcargo [^\n]+", text.replace("\\\n", " ")):
            for selected in SELECTION.findall(command):
                selected = selected.strip("\"'")
                if selected.startswith("$RUNNER_TEMP/"):
                    continue  # built from outside the checkout
                if selected.endswith("Cargo.toml"):
                    owner = self.workspace.owner(str(Path(selected).parent))
                    packages |= {owner} if owner else self.workspace.path_dependencies(selected)
                else:
                    packages.add(selected)
        self.assertLessEqual(packages, set(self.workspace.dirs), job)
        packages = {
            self.workspace.by_dir[path] for path in self.workspace.dependency_paths(packages)
            if path in self.workspace.by_dir
        }
        files: set[str] = set()
        for word in re.split(r"[\s\"'=]+", text):
            for name in braces(word.strip("$(){}`;|&").removeprefix("./")):
                if not name.strip("*/."):
                    continue
                name = os.path.normpath(name)
                files |= {
                    path for path in self.tracked
                    if path == name or path.startswith(name.rstrip("/") + "/")
                    or ("*" in name and ("/" in name or "/" not in path) and fnmatch.fnmatchcase(path, name))
                }
        return packages, files

    def test_side_jobs_follow_what_their_steps_read(self) -> None:
        # The jobs that run `glu ci` build the whole workspace and are planned
        # for any package.
        jobs = workflow_jobs(".github/workflows/ci.yml")
        side: list[str] = [job for job in plan.JOBS if "glu ci" not in jobs[job]]
        self.assertLessEqual(
            {"lake", "independent-client", "kernel-checker", "mounted-lookup-scale", "mounted-overlayfs",
             "mounted-replay", "milawa", "replay"},
            set(side),
        )
        for job in side:
            packages, files = self.requirements(job)
            with self.subTest(job=job):
                self.assertTrue(packages)
                self.assertTrue(files)
                missed: list[str] = [
                    name for name in sorted(packages)
                    if job not in plan.plan(self.workspace, modified(f"{self.workspace.dirs[name]}/src/x.rs"))["jobs"]
                ]
                missed += [
                    path for path in sorted(files)
                    if job not in plan.plan(self.workspace, modified(path))["jobs"]
                ]
                self.assertEqual(missed, [])

    def test_side_jobs_skip_changes_they_cannot_read(self) -> None:
        side: list[str] = ["independent-client", "kernel-checker", "mounted-lookup-scale",
                "mounted-overlayfs", "mounted-replay"]

        def planned(path: str) -> list[str]:
            value = plan.plan(self.workspace, modified(path))
            plan.check_plan(value)
            self.assertFalse(value["full"], path)
            return [job for job in side if job in value["jobs"]]

        self.assertEqual(planned("crates/math/hol/src/lib.rs"), [])
        self.assertEqual(planned("crates/cas/overlay/src/lib.rs"), ["mounted-overlayfs"])
        self.assertEqual(planned("crates/lean/kernel-checker/src/main.rs"), ["kernel-checker"])
        self.assertEqual(planned("crates/python/about.toml"), ["kernel-checker"])
        self.assertEqual(planned("crates/cas/mount-workspace/tests/mounted_compat.py"),
                         ["mounted-lookup-scale", "mounted-replay"])
        # Packages in the mounted jobs' dependencies mention this area, so
        # every one of them runs.
        self.assertEqual(planned("prototypes/cas-provider-laws/vectors/revocation-delivery.json"), side)
        # The kernel checker uses the Python package, whose registry client has
        # an optional command that mounts.
        self.assertEqual(planned("crates/cas/mount/clients/casctl.c"), side)
        self.assertEqual(planned("crates/lib/dasl/src/lib.rs"), side)
        for path in ("vendor/fuser/src/lib.rs", "rust-toolchain.toml", "Cargo.lock", "LICENSE-MIT"):
            self.assertTrue(plan.plan(self.workspace, modified(path))["full"], path)

    def test_lake_routes_its_packages_and_direct_inputs(self):
        for path, expected in {
            "docs/python/index.md": False,
            "crates/math/hol/src/lib.rs": False,
            "crates/python/tests/test_types.py": False,
            "crates/cas/mount/clients/independent/lean/Check.lean": True,
            "crates/python/about.toml": True,
            "crates/lean/cache/lake-overlays": True,
            "crates/lean/ltar/tests/fixtures/module.ltar": True,
            "crates/lib/dasl/src/lib.rs": True,
        }.items():
            with self.subTest(path=path):
                value = plan.plan(self.workspace, modified(path))
                self.assertFalse(value["full"])
                self.assertEqual("lake" in value["jobs"], expected)

    def test_lake_rust_paths_do_not_read_ancestor_directories(self):
        # A read of an ancestor can reach any package underneath it.
        packages = self.workspace.dependency_paths(plan.JOBS["lake"])
        unbounded = []
        for path in self.files:
            if not path.endswith(".rs"):
                continue
            owner = self.workspace.owner(path)
            if owner is None:
                continue
            home = ROOT / self.workspace.dirs[owner]
            if home.as_posix() not in packages:
                continue
            source = ROOT / path
            text = source.read_text(encoding="utf-8")
            for anchor in RUST_PATH_READ.finditer(text):
                directory = home if anchor[0] == "CARGO_MANIFEST_DIR" else source.parent
                statement = text[anchor.end():].split(";", 1)[0]
                for literal in LITERAL.findall(statement):
                    if literal.startswith("../"):
                        target = Path(os.path.abspath(directory / literal))
                        if target in home.parents:
                            unbounded.append((path, literal))
        self.assertEqual(unbounded, [])

    def test_representative_changes(self):
        storage = plan.plan(self.workspace, modified("crates/kv/s3/src/lib.rs"))
        self.assertFalse(storage["full"])
        self.assertFalse(any(s["name"].startswith(("hol", "wasm")) for s in storage["shards"]))
        kernel = plan.plan(self.workspace, modified("crates/lib/num/src/lib.rs"))
        self.assertIn("hol-iter", [s["name"] for s in kernel["shards"]])
        self.assertNotIn("cas", [s["name"] for s in kernel["shards"]])
        for value in (storage, kernel):
            plan.check_plan(value)

    def test_wheel_paths_cover_python_dependencies(self) -> None:
        # The wheel workflow shares its directory filters between pushes and
        # pull requests. Check all local dependencies from cargo metadata.
        workflow = (ROOT / ".github/workflows/python-wheels.yml").read_text()
        paths = workflow.split("paths: &wheel-paths", 1)[1].split("    tags:", 1)[0]
        self.assertIn("pull_request:\n    paths: *wheel-paths", workflow)
        prefixes = tuple(re.findall(r"^      - '([^'*]+/)\*\*'$", paths, re.M))
        for path in self.workspace.dependency_paths(["covalence-python"]):
            directory = Path(path).relative_to(ROOT).as_posix() + "/"
            self.assertTrue(directory.startswith(prefixes), directory)

    def test_the_workflow_waits_for_every_job(self) -> None:
        workflow = (ROOT / ".github/workflows/ci.yml").read_text()
        verdict = workflow[workflow.index("\n  check:"):]
        listed = re.search(r"needs: \[([^\]]*)\]", verdict)
        assert listed is not None, "the check job lists no needs"
        needs = listed.group(1)
        self.assertEqual(
            {need.strip() for need in needs.split(",")}, set(plan.JOBS) | {"rust", "plan"}
        )
        self.assertIn('--event "$EVENT"', verdict)
        # Only an intentional skip bypasses Lake and the verdict. A planner
        # failure still runs Lake and fails the verdict.
        self.assertIn("if: always() && needs.plan.result != 'skipped'", verdict)
        jobs = workflow_jobs(".github/workflows/ci.yml")
        for job in plan.JOBS:
            with self.subTest(job=job):
                self.assertRegex(jobs[job], r"\n    needs: plan\n")
                if job == "lake":
                    self.assertIn(
                        "!cancelled() && needs.plan.result != 'skipped' && "
                        "(needs.plan.result != 'success' || needs.plan.outputs.lake != 'false') }}",
                        " ".join(jobs[job].split()),
                    )
                else:
                    self.assertIn(f"\n    if: needs.plan.outputs.{job} == 'true'\n", jobs[job])
                self.assertIn(f"\n      {job}: ${{{{ steps.plan.outputs.{job} }}}}\n", jobs["plan"])

    def test_the_workflow_plans_from_trusted_inputs(self):
        workflow = (ROOT / ".github/workflows/ci.yml").read_text()
        job = workflow[workflow.index("\n  plan:"):workflow.index("\n  lint:")]
        self.assertIn("-m unittest discover -s tools/glu -p test_plan.py", job)
        self.assertLess(job.index("test_plan.py"), job.index("plan.py plan"))
        self.assertIn('[ "$BASE" != main ]', job)
        self.assertIn("git diff --quiet 'HEAD^1' HEAD -- .github tools/glu bin", job)
        self.assertLess(job.index("git diff --quiet"), job.index("--base 'HEAD^1'"))


if __name__ == "__main__":
    unittest.main()
