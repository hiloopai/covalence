"""Core-Lean-only controls for typed verification metadata and tag persistence.

Reference resolution and theorem/axiom inspection belong to the independent
exporter; registering a Name is intentionally not a verification result.
"""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__import__("os").environ.get("SILMARIL_ROOT", Path.cwd())).resolve()

HEADER = """module
public import Silmaril.Verification.Record
open Lean Silmaril.Verification
@[expose] public section
theorem clean : True := True.intro
def base : VerificationRecord := {
  id := "example", title := "Example", architecture := "test",
  claims := [{ theoremName := `clean, role := "functional" }] }
"""


class RecordTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        def unavailable(message):
            if os.environ.get("VERIFICATION_REQUIRE_LEAN") == "1":
                raise RuntimeError(message)
            raise unittest.SkipTest(message)

        if not shutil.which("lean"):
            unavailable("pinned Lean toolchain is not installed")
        prefix = subprocess.run(["lean", "--print-prefix"], cwd=ROOT,
                                capture_output=True, text=True)
        if prefix.returncode:
            unavailable("pinned Lean toolchain is not available: " + prefix.stderr)
        cls.lean = Path(prefix.stdout.strip()) / "bin/lean"
        cls.temporary = tempfile.TemporaryDirectory(prefix="sil-record-")
        cls.directory = Path(cls.temporary.name)
        cls.env = dict(os.environ, LEAN_PATH=str(cls.directory),
                       PATH=str(cls.lean.parent) + os.pathsep + os.environ.get("PATH", ""))
        output = cls.directory / "Silmaril/Verification/Record.olean"
        output.parent.mkdir(parents=True, exist_ok=True)
        result = subprocess.run([
            str(cls.lean), "-DautoImplicit=false", "-DwarningAsError=true",
            "-o", str(output), "Silmaril/Verification/Record.lean",
        ], cwd=ROOT, env=cls.env, capture_output=True, text=True, timeout=60)
        if result.returncode:
            cls.temporary.cleanup()
            raise RuntimeError(result.stdout + result.stderr)

    @classmethod
    def tearDownClass(cls):
        cls.temporary.cleanup()

    def compile(self, name, source):
        path = self.directory / (name + ".lean")
        path.write_text(source)
        return subprocess.run([
            str(self.lean), "-DautoImplicit=false", "-DwarningAsError=true",
            "-o", str(path.with_suffix(".olean")), str(path),
        ], cwd=self.directory, env=self.env, capture_output=True, text=True, timeout=60)

    def assert_compiles(self, name, source):
        result = self.compile(name, source)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_public_registration_survives_import_and_preserves_typed_data(self):
        self.assert_compiles("RecordFixture", HEADER + """
namespace Fixture
@[verification_record]
def record : VerificationRecord := {
  id := "imported", title := "Imported", architecture := "test", artifact := some `embedded,
  specification := some `contract, entry := some `Entry, post := some `Post,
  claims := [{ theoremName := `clean, role := "block-structure", scope := .block "block_0", assumptions := ["isa"] }],
  assumptions := [{ id := "isa", description := "Reviewed ISA model", dischargedBy := some `clean }] }
end Fixture
""")
        self.assert_compiles("RecordImport", """module
public import RecordFixture
open Lean Silmaril.Verification
@[expose] public section
@[verification_record]
def localRecord : VerificationRecord := {
  id := "local", title := "Local", architecture := "test",
  claims := [{ theoremName := `clean, role := "functional" }] }
def untagged : VerificationRecord := base
example : Fixture.record.claims.head!.scope = .block "block_0" := rfl
example : Fixture.record.specification = some `contract := rfl
example : Fixture.record.assumptions.head!.dischargedBy = some `clean := rfl
run_cmd do
  let env ← getEnv
  let names := Records.entries env
  unless names.size == 2 && names.contains `Fixture.record && names.contains `localRecord do
    throwError "registry persistence/order mismatch: {names}"
  unless Records.contains env `Fixture.record && Records.contains env `localRecord &&
      !Records.contains env `untagged && !Records.contains env `missing do
    throwError "tag membership changed across import"
""")

    def test_malformed_metadata_is_rejected(self):
        mutations = [
            ('{ base with id := " \\t" }', "id must not be blank"),
            ('{ base with title := "" }', "title must not be blank"),
            ('{ base with architecture := "\\n" }', "architecture must not be blank"),
            ('{ base with claims := [] }', "claims must not be empty"),
            ('{ base with program := some .anonymous }', "program must name a declaration"),
            ('{ base with claims := [{ theoremName := .anonymous, role := "result" }] }',
             "claim theoremName must name a theorem"),
            ('{ base with claims := [{ theoremName := `clean, role := " " }] }',
             "claim role must not be blank"),
            ('{ base with claims := [{ theoremName := `clean, role := "structure", scope := .block "" }] }',
             "claim block id must not be blank"),
            ('{ base with assumptions := [{ id := "a", description := "" }] }',
             "assumption a: description must not be blank"),
            ('{ base with assumptions := [{ id := "a", description := "one" }, '
             '{ id := "a", description := "two" }] }', "duplicate assumption id: a"),
            ('{ base with claims := [{ theoremName := `clean, role := "result", assumptions := ["missing"] }] }',
             "claim clean: unknown assumption id: missing"),
        ]
        for index, (value, message) in enumerate(mutations):
            with self.subTest(message=message):
                result = self.compile(f"Malformed{index}", HEADER +
                                      f"\n@[verification_record] def bad : VerificationRecord := {value}\n")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("verification_record: " + message, result.stdout + result.stderr)

    def test_wrong_declaration_kinds_are_rejected(self):
        mutations = [
            ("@[verification_record] def wrong : Nat := 0",
             "closed, safe definition of VerificationRecord"),
            ("@[verification_record] def parameterized (_n : Nat) : VerificationRecord := base",
             "closed, safe definition of VerificationRecord"),
            ("@[verification_record] unsafe def unsafeRecord : VerificationRecord := base",
             "closed, safe definition of VerificationRecord"),
            ("@[verification_record] theorem aTheorem : True := True.intro",
             "requires a definition of VerificationRecord"),
        ]
        for index, (declaration, message) in enumerate(mutations):
            with self.subTest(declaration=declaration):
                result = self.compile(f"WrongKind{index}", HEADER + declaration)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stdout + result.stderr)

    def test_failed_annotations_do_not_pollute_registry(self):
        self.assert_compiles("RecordRollback", HEADER + """
def invalid : VerificationRecord := { base with title := "" }
/-- error: verification_record: title must not be blank -/
#guard_msgs in
attribute [verification_record] invalid
@[verification_record] def valid : VerificationRecord := base
/-- error: verification_record is already set on `valid` -/
#guard_msgs in
attribute [verification_record] valid
run_cmd do
  let env ← getEnv
  unless Records.entries env == #[`valid] && !Records.contains env `invalid do
    throwError "a rejected annotation modified the registry"
""")

    def test_registration_is_not_reference_or_duplicate_id_certification(self):
        self.assert_compiles("RecordDiscoveryOnly", HEADER + """
-- Reference validation and collection-wide ID uniqueness are exporter duties.
@[verification_record]
def missingReference : VerificationRecord := {
  base with claims := [{ theoremName := `DoesNotExist, role := "author-claim" }] }
@[verification_record]
def nonTheoremReference : VerificationRecord := {
  base with claims := [{ theoremName := `base, role := "author-claim" }] }
run_cmd do
  unless (Records.entries (← getEnv)).size == 2 do
    throwError "discovery confused metadata with theorem checking"
""")


if __name__ == "__main__":
    unittest.main()
