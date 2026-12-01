"""Run the provenance attribute controls using only the pinned Core Lean toolchain."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__import__("os").environ.get("SILMARIL_ROOT", Path.cwd())).resolve()


class ProvenanceTests(unittest.TestCase):
    def test_attribute_controls(self):
        def unavailable(message):
            if os.environ.get("VERIFICATION_REQUIRE_LEAN") == "1":
                self.fail(message)
            self.skipTest(message)

        if not shutil.which("lean"):
            unavailable("pinned Lean toolchain is not installed")
        prefix = subprocess.run(["lean", "--print-prefix"], cwd=ROOT,
                                capture_output=True, text=True)
        if prefix.returncode:
            unavailable("pinned Lean toolchain is not available: " + prefix.stderr)
        lean = Path(prefix.stdout.strip()) / "bin/lean"
        with tempfile.TemporaryDirectory(prefix="sil-provenance-") as directory:
            output = Path(directory)
            env = dict(os.environ, LEAN_PATH=str(output))
            # Keep the original module paths in the temporary output tree so
            # imports exercise persisted attribute data rather than one session.
            for relative in ["Silmaril/Verification/Provenance.lean",
                             "tests/verification/ProvenanceFixture.lean",
                             "tests/verification/Provenance.lean"]:
                olean = (output / relative).with_suffix(".olean")
                olean.parent.mkdir(parents=True, exist_ok=True)
                result = subprocess.run([str(lean), "-DautoImplicit=false",
                                         "-DwarningAsError=true", "-o", str(olean), relative],
                                        cwd=ROOT, env=env, capture_output=True, text=True, timeout=60)
                self.assertEqual(result.returncode, 0,
                                 f"{relative}:\n{result.stdout}{result.stderr}")


if __name__ == "__main__":
    unittest.main()
