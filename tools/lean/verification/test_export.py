#!/usr/bin/env python3
"""Integration controls for the elaborated Lean verification-record exporter.

Requires the targeted `Silmaril.Verification.Export` build. Fixtures live in a
temporary Lean module; no fake verification results enter the library registry.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__import__("os").environ.get("SILMARIL_ROOT", Path.cwd())).resolve()

FIXTURE = """module
public import Silmaril.Verification.Export
@[expose] public section
namespace ExportFixture
open Silmaril Silmaril.Verification

def code : List X86.Byte := [195]
def program : X86.Verify.Program := ⟨0, #[⟨0, .ret, 1⟩]⟩
def blocks : X86.Verify.BlockProgram := ⟨0, #[⟨program.instructions, [.ret]⟩]⟩
def Contract : Prop := True
structure Entry : Prop where
  admitted : True
def Post : Prop := True
theorem correct : Contract := True.intro
theorem usesChoice : ∃ n : Nat, n = Classical.choice (show Nonempty Nat from ⟨0⟩) :=
  ⟨_, rfl⟩

@[verification_record] def good : VerificationRecord := {
  id := "fixture", title := "Fixture", architecture := "x86_64"
  code := some ``code, program := some ``program, blocks := some ``blocks
  specification := some ``Contract, entry := some ``Entry, post := some ``Post
  claims := [{theoremName := ``correct, role := "semantic", scope := .block "block_0"},
    {theoremName := ``usesChoice, role := "axiom-audit-control"}] }

@[verification_record] def badReference : VerificationRecord := {
  good with id := "bad-reference", specification := some `Does.Not.Exist }
@[verification_record] def badClaim : VerificationRecord := {
  good with id := "bad-claim", claims := [{theoremName := ``Contract, role := "semantic"}] }
@[verification_record] def badProgram : VerificationRecord := {
  good with id := "bad-program", program := some ``code }
@[verification_record] def badCode : VerificationRecord := {
  good with id := "bad-code", code := some ``program }
@[verification_record] def missingBlock : VerificationRecord := {
  good with id := "missing-block", claims := [
    {theoremName := ``correct, role := "semantic", scope := .block "block_99"}] }
@[verification_record] def badDischarge : VerificationRecord := {
  good with id := "bad-discharge", assumptions := [
    {id := "model", description := "Fixture assumption", dischargedBy := some ``Contract}] }
@[verification_record] def duplicate : VerificationRecord := good
def unregistered : VerificationRecord := {good with id := "unregistered"}

def assemblySource : String := "ret"
def otherAssembly : String := "nop"
set_option maxRecDepth 100000 in
theorem assembly_checked : program.ParsesAssembly assemblySource := by
  unfold X86.Verify.Program.ParsesAssembly
  rfl
@[verification_record] def withAssembly : VerificationRecord := {
  good with
    id := "with-assembly", assemblySource := some ``assemblySource,
    claims := good.claims ++ [{theoremName := ``assembly_checked, role := "assembly-correspondence"}] }
@[verification_record] def misleadingAssemblyRole : VerificationRecord := {
  good with
    id := "misleading-role", assemblySource := some ``assemblySource,
    claims := [{theoremName := ``correct, role := "assembly-correspondence"}] }
@[verification_record] def wrongAssembly : VerificationRecord := {
  withAssembly with id := "wrong-assembly", assemblySource := some ``otherAssembly }
@[verification_record] def badAssemblyType : VerificationRecord := {
  good with id := "bad-assembly-type", assemblySource := some ``program }

@[verification_record] def generic : VerificationRecord := {
  id := "generic", title := "Generic function claim", architecture := "example"
  specification := some ``Contract
  claims := [{theoremName := ``correct, role := "semantic"}] }
@[verification_record] def genericBlock : VerificationRecord := {
  generic with id := "generic-block", claims := [
    {theoremName := ``correct, role := "semantic", scope := .block "block_0"}] }
@[verification_record] def withoutBlocks : VerificationRecord := {
  good with id := "without-blocks", blocks := none }
end ExportFixture
"""


class ExportTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        if not (ROOT / ".lake/build/lib/lean/Silmaril/Verification/Export.olean").is_file():
            message = "targeted Silmaril.Verification.Export build is unavailable"
            if os.environ.get("VERIFICATION_REQUIRE_EXPORT") == "1":
                raise RuntimeError(message)
            raise unittest.SkipTest(message)
        cls.temporary = tempfile.TemporaryDirectory(prefix="silmaril-export-")
        cls.directory = Path(cls.temporary.name)
        cls.environment = dict(os.environ)
        prior = cls.environment.get("LEAN_PATH", "")
        cls.environment["LEAN_PATH"] = str(cls.directory) + (os.pathsep + prior if prior else "")
        fixture = cls.directory / "ExportFixture.lean"
        fixture.write_text(FIXTURE)
        result = cls.command("lake", "env", "lean", "-R", str(cls.directory),
                             "-o", str(fixture.with_suffix(".olean")), str(fixture))
        if result.returncode:
            raise RuntimeError(f"Lean exporter fixture did not compile:\n{result.stdout}\n{result.stderr}")

    @classmethod
    def tearDownClass(cls) -> None:
        cls.temporary.cleanup()

    @classmethod
    def command(cls, *arguments: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(arguments, cwd=ROOT, env=cls.environment, text=True, capture_output=True)

    def export(self, *records: str) -> subprocess.CompletedProcess[str]:
        return self.command("lake", "env", "lean", "--run", "scripts/verification/Export.lean",
                            "ExportFixture", *(f"ExportFixture.{name}" for name in records))

    def test_actual_types_specifications_bytes_and_axioms(self) -> None:
        result = self.export("good")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        report = json.loads(result.stdout)
        self.assertEqual(report["schema"], "silmaril.verification-database.v1")
        record, = report["records"]
        self.assertEqual(record["module"], "ExportFixture")
        self.assertEqual(record["claims"][0]["type"], "ExportFixture.Contract")
        self.assertEqual(record["claims"][0]["axioms"], [])
        self.assertIn("Classical.choice", record["claims"][1]["axioms"])
        definitions = {entry["name"]: entry for entry in record["specificationDeclarations"]}
        self.assertIn("True", definitions["ExportFixture.Contract"]["value"])
        self.assertIn("True", definitions["ExportFixture.Entry"]["constructors"][0]["type"])
        instruction, = record["details"]["program"]["instructions"]
        self.assertEqual(instruction["bytes"], [195])
        self.assertEqual(instruction["hex"], "c3")
        self.assertEqual(instruction["assembly"], "ret")
        block, = record["details"]["blocks"]["blocks"]
        self.assertEqual(block["id"], "block_0")
        self.assertEqual(block["successors"], [{"kind": "return", "target": None}])
        self.assertTrue(record["details"]["displayChecks"]["blocksFlattenToProgram"])

    def test_deterministic_output(self) -> None:
        first = self.export("good")
        second = self.export("good")
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
        self.assertEqual(first.stdout, second.stdout)

    def test_assembly_evidence_uses_actual_theorem_type(self) -> None:
        result = self.export("withAssembly")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        assembly = json.loads(result.stdout)["records"][0]["details"]["leanAssembly"]
        self.assertEqual(assembly["source"], "ret")
        self.assertEqual(assembly["lean"], 'x86% "ret"')
        self.assertEqual(assembly["correspondenceTheorem"], "ExportFixture.assembly_checked")
        self.assertTrue(assembly["parseMatchesProgram"])
        misleading = self.export("misleadingAssemblyRole")
        self.assertEqual(misleading.returncode, 0, misleading.stdout + misleading.stderr)
        self.assertIsNone(json.loads(misleading.stdout)["records"][0]["details"]
                          ["leanAssembly"]["correspondenceTheorem"])
        for name, message in [("wrongAssembly", "does not parse"),
                              ("badAssemblyType", "unexpected type")]:
            bad = self.export(name)
            self.assertNotEqual(bad.returncode, 0)
            self.assertIn(message, bad.stdout + bad.stderr)

    def test_rejects_bad_references_and_types(self) -> None:
        for record, message in [
            ("badReference", "Does.Not.Exist"),
            ("badClaim", "is not a theorem"),
            ("badProgram", "unexpected type"),
            ("badCode", "unexpected type"),
            ("missingBlock", "nonexistent block id"),
            ("badDischarge", "is not a theorem"),
            ("unregistered", "not a registered verification record"),
        ]:
            with self.subTest(record=record):
                result = self.export(record)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stdout + result.stderr)

    def test_rejects_duplicate_ids(self) -> None:
        result = self.export("good", "duplicate")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("duplicate verification record id", result.stdout + result.stderr)

    def test_generic_functions_and_missing_block_adapters(self) -> None:
        result = self.export("generic")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        record, = json.loads(result.stdout)["records"]
        self.assertEqual(record["architecture"], "example")
        self.assertIsNone(record["details"])
        self.assertIsNone(record["references"]["program"])
        self.assertEqual(record["claims"][0]["type"], "ExportFixture.Contract")
        for name, message in [("genericBlock", "requires a supported architecture block adapter"),
                              ("withoutBlocks", "has no block representation")]:
            with self.subTest(record=name):
                result = self.export(name)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
