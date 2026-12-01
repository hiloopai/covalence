"""Positive and negative controls for the verification entry point.

Core Lean controls need the pinned toolchain, but no Lake packages or Mathlib.
"""

import copy
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import check
import x86_emit


class CatalogueTests(unittest.TestCase):
    def test_repository_catalogue(self):
        self.assertEqual(set(check.load_cases()), {
            "rv64-sum", "rv64-copy", "rv64-linux-sum", "x86-sha256-o2",
            "x86-right-rot", "x86-md5-memcpy", "x86-call-add",
            "x86-program-representations", "x86-cfg-institution", "core-compiler",
            "c-acsl-triangular", "c-refinedc-add1", "c-refinedc-max",
            "cn-buddy-readback", "compcert-register-pipeline",
            "compcert-spine-lift", "compcert-x86-call-add", "cn-buddy-lps",
            "cn-buddy64-generated", "compcert-structural-vc",
            "c-refinedc-owned-byte",
            "compcert-statements-lir", "c-refinedc-owned-frontend",
            "compcert-controlflow-lir", "compcert-target-path-rtl",
            "cn-buddy64-binary", "cn-buddy-split-metadata", "cn-buddy-split-chain", "cn-buddy-split-chain-lir",
            "compcert-controlflow-rv64", "compcert-controlflow-rv64-universal", "c1-lir-byte-memory",
            "owned-u8-increment-c1-lir", "owned-u8-increment-rv64",
            "owned-lir-goal-equivalence",
            "owned-u8-swap-c1-lir", "owned-u8-swap-lir-contract",
            "signed-assertion-lowering", "c-refinedc-add1-signed-lir",
            "rv64-lps-byte-memory",
            "signed-c0-ir", "signed-c0-safety-checker", "signed-c0-x86-add", "owned-u8-lps-sequence",
            "signed-c0-institution", "signed-c0-comparisons", "c-refinedc-max-lir",
            "cn-buddy-runtime-loop-lir", "cn-buddy-source-while",
            "cn-buddy-source-runtime-lir", "cn-buddy-loop-readback",
            "cn-buddy-general-source-while", "cn-buddy-general-runtime-lir",
            "c1-lir-scalar-memory", "owned-u64-read-c1-lir",
            "owned-u64-read-rv64",
            "c1-lir-byte-array-writes", "c1-lir-scalar-stores",
            "owned-u64-write-c1-lir", "owned-u64-write-rv64",
            "owned-u64-write-contract-readback",
            "c1-call-setup", "refinedc-owned-u64-frontend",
        })

    def test_invalid_catalogues_are_rejected(self):
        original = json.loads(check.CATALOGUE.read_text())
        mutations = [
            lambda d: d.update(schema="unknown"),
            lambda d: d["cases"].append(copy.deepcopy(d["cases"][0])),
            lambda d: d["cases"][0].update(declarations=[]),
            lambda d: d["cases"][0].update(module="Silmaril.DoesNotExist"),
            lambda d: d["cases"][0].update(module="../Silmaril"),
            lambda d: d["cases"][0].update(guide="../README.md"),
            lambda d: d["cases"][0].update(riscv_artifact="unrecognized"),
            lambda d: d["cases"][0].update(declarations=["Bad; command"]),
            lambda d: d["cases"][0].update(declarations=["Silmaril.x", "Silmaril.x"]),
        ]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "cases.json"
            for mutation in mutations:
                with self.subTest(mutation=mutation):
                    data = copy.deepcopy(original)
                    mutation(data)
                    path.write_text(json.dumps(data))
                    with self.assertRaises(ValueError):
                        check.load_cases(path)

    def test_unknown_case_is_not_success(self):
        result = subprocess.run([sys.executable, str(Path(check.__file__)),
                                 "--check", "--case", "typo"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn("unknown case", result.stderr)

    def test_x86_catalogue_drift_is_rejected(self):
        cases = check.load_cases()
        cases["x86-right-rot"]["module"] = cases["x86-call-add"]["module"]
        with self.assertRaisesRegex(ValueError, "catalogue differs"):
            check.check_x86_fixtures(cases, ["x86-right-rot"])

    def test_x86_artifact_drift_is_rejected_without_lean(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            fixture = root / "verification/x86"
            fixture.mkdir(parents=True)
            original = check.ROOT / "verification/x86"
            shutil.copy(original / "right_rot.json", fixture)
            raw = bytearray.fromhex((original / "right_rot.elf.hex").read_text())
            raw[-1] ^= 1
            (fixture / "right_rot.elf.hex").write_text(raw.hex())
            with patch.object(x86_emit, "ROOT", root):
                with self.assertRaisesRegex(ValueError, "size and SHA-256"):
                    check.check_x86_fixtures(check.load_cases(), ["x86-right-rot"])


class AxiomAuditTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        def unavailable(message):
            if os.environ.get("VERIFICATION_REQUIRE_LEAN") == "1":
                raise RuntimeError(message)
            raise unittest.SkipTest(message)

        if not shutil.which("lean"):
            unavailable("pinned Lean toolchain is not installed")
        # Resolve Elan's proxy before changing cwd to the isolated fixture.
        result = subprocess.run(["lean", "--print-prefix"], cwd=check.ROOT,
                                capture_output=True, text=True)
        if result.returncode:
            unavailable("pinned Lean toolchain is not available: " + result.stderr)
        cls.lean = Path(result.stdout.strip()) / "bin/lean"
        cls.temporary = tempfile.TemporaryDirectory()
        cls.directory = Path(cls.temporary.name)
        # findSysroot invokes `lean` internally. Child processes must also use
        # the resolved binary; CI has no global default Elan toolchain.
        cls.env = dict(os.environ, LEAN_PATH=str(cls.directory),
                       PATH=str(cls.lean.parent) + os.pathsep + os.environ.get("PATH", ""),
                       ELAN_HOME=str(cls.directory / "elan-without-default"))
        (cls.directory / "Fixture.lean").write_text("""import Lean
namespace Fixture
theorem clean : 2 + 2 = 4 := rfl
axiom unrelated : False
axiom custom : 2 + 2 = 5
theorem tainted : 2 + 2 = 5 := custom
theorem hole : 2 + 2 = 5 := by sorry
theorem native : (List.range 10).length = 10 := by native_decide
def value : Nat := 4
end Fixture
""")
        result = subprocess.run([str(cls.lean), "-o", "Fixture.olean", "Fixture.lean"],
                                cwd=cls.directory, env=cls.env, capture_output=True, text=True)
        if result.returncode:
            cls.temporary.cleanup()
            raise RuntimeError(result.stdout + result.stderr)

    @classmethod
    def tearDownClass(cls):
        cls.temporary.cleanup()

    def audit(self, *roots, policy=None):
        return subprocess.run([
            str(self.lean), "-DwarningAsError=true", "--run",
            str(check.ROOT / "scripts/verification/Audit.lean"),
            str(policy or check.ROOT / "scripts/axioms.json"), "Fixture", *roots,
        ], cwd=self.directory, env=self.env, capture_output=True, text=True)

    def test_clean_theorem_with_unused_unapproved_axiom(self):
        result = self.audit("Fixture.clean")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(json.loads(result.stdout), [{"declaration": "Fixture.clean", "axioms": []}])

    def test_custom_sorry_and_native_dependencies_are_rejected(self):
        for name, axiom in [("tainted", "Fixture.custom"), ("hole", "sorryAx"), ("native", "unapproved axiom")]:
            with self.subTest(name=name):
                result = self.audit("Fixture." + name)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(axiom, result.stdout + result.stderr)

    def test_non_theorems_missing_roots_and_empty_selection_are_rejected(self):
        for roots in [("Fixture.value",), ("Fixture.custom",), ("Fixture.absent",), ()]:
            with self.subTest(roots=roots):
                result = self.audit(*roots)
                self.assertNotEqual(result.returncode, 0)

    def test_one_good_root_does_not_hide_a_bad_one(self):
        result = self.audit("Fixture.clean", "Fixture.tainted")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Fixture.custom", result.stdout + result.stderr)

    def test_sorry_cannot_be_allowlisted(self):
        policy = self.directory / "axioms.json"
        policy.write_text(json.dumps([{"name": "sorryAx", "reason": "invalid bypass"}]))
        result = self.audit("Fixture.clean", policy=policy)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("invalid axiom allowance", result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
