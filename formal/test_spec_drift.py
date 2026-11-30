"""Tests of the spec-drift check, against this checkout's own configuration."""

import unittest
import subprocess
from unittest.mock import Mock, patch
from pathlib import Path

import spec_drift

ROOT = Path(__file__).resolve().parent.parent
CONFIG = spec_drift.Config.load(ROOT / "formal" / "spec-drift.toml")
GUARDED = "crates/cas/workspace/src/journal.rs"


def verdict(files, body=""):
    return spec_drift.check(files, body, CONFIG, ROOT)[0]


class Globs(unittest.TestCase):
    def test_star_stays_in_one_segment(self):
        self.assertTrue(spec_drift.matches("crates/kv/s3/src/lib.rs", ["crates/kv/*/src/**"]))
        self.assertFalse(spec_drift.matches("crates/kv/a/b/src/lib.rs", ["crates/kv/*/src/**"]))

    def test_double_star_crosses_segments_and_matches_none(self):
        self.assertTrue(spec_drift.matches("crates/cas/vfs/SPEC.md", ["crates/**/SPEC.md"]))
        self.assertTrue(spec_drift.matches("crates/SPEC.md", ["crates/**/SPEC.md"]))
        self.assertFalse(spec_drift.matches("crates/cas/vfs/SPEC.md.orig", ["crates/**/SPEC.md"]))


class Verdicts(unittest.TestCase):
    def test_unguarded_change_passes(self):
        self.assertTrue(verdict(["README.md", "tools/glu/src/main.rs", "crates/cas/workspace/tests/a.rs"]))

    def test_guarded_change_alone_fails(self):
        self.assertFalse(verdict([GUARDED]))
        self.assertFalse(verdict(["crates/cas/mount/src/fuse.rs"], "Fixes a typo."))
        self.assertFalse(verdict(["crates/cas/vfs/SPEC.md"]))

    def test_every_guard_area_is_reachable(self):
        for path in ("crates/cas/sqlite/src/lib.rs", "crates/lib/cid/src/lib.rs",
                     "crates/git/import/src/lib.rs", "crates/cas/workspace/src/journal.rs",
                     "crates/cas/mount-workspace/src/lib.rs", "crates/cas/checked/src/scope.rs",
                     "crates/lib/git/src/lib.rs", "crates/python/src/vfs.rs",
                     "crates/python/src/streams/download.rs", "crates/python/src/streams/upload.rs",
                     "crates/cas/checked/Cargo.toml"):
            self.assertTrue((ROOT / path).is_file(), path)
            self.assertFalse(verdict([path]), path)

    def test_exempt_files_do_not_count(self):
        self.assertTrue(verdict(["crates/cas/sqlite/README.md", "crates/cas/kv/benches/get.rs"]))

    def test_model_change_passes(self):
        self.assertTrue(verdict([GUARDED, "prototypes/cas-provider-laws/SnapshotLaws.lean"]))
        self.assertTrue(verdict([GUARDED, "crates/cas/vfs/formal/FsDeltaLaws.lean"]))

    def test_documentation_and_generated_output_are_not_model_changes(self):
        for path in ("formal/SPEC-DELTA.md", "formal/spec-drift.toml",
                     "prototypes/cas-provider-laws/README.md",
                     "prototypes/cas-provider-laws/vectors/snapshot.json"):
            self.assertFalse(verdict([GUARDED, path]), path)

    def test_claim_must_name_something_that_exists(self):
        self.assertTrue(verdict([GUARDED], "Formal: no semantic change — CasSnapshot.one_receipt_per_cut"))
        self.assertTrue(verdict([GUARDED], "Speedup.\n\n- **Formal:** no semantic change - `one_receipt_per_cut`."))
        self.assertTrue(verdict([GUARDED], "Formal: no semantic change: covered by vectors/snapshot.json"))
        self.assertTrue(verdict([GUARDED], "formal: No Semantic Change – dual-cursor.json replay"))
        self.assertFalse(verdict([GUARDED], "Formal: no semantic change — n/a"))
        self.assertFalse(verdict([GUARDED], "Formal: no semantic change — no_such_theorem"))
        self.assertFalse(verdict([GUARDED], "Formal: no semantic change"))

    def test_claim_inside_a_comment_does_not_count(self):
        self.assertFalse(verdict([GUARDED], "<!-- Formal: no semantic change — one_receipt_per_cut -->"))

    def test_companion_must_be_an_allowed_repository(self):
        repo = "hiloopai/covalence"
        for ref in (repo + "#54", "https://github.com/" + repo + "/pull/54"):
            lookup = Mock(return_value=["prototypes/cas-provider-laws/CheckedExport.lean"])
            self.assertTrue(spec_drift.check([GUARDED], "Formal: companion " + ref, CONFIG, ROOT, lookup)[0])
            lookup.assert_called_once_with(repo, "54")
        self.assertFalse(verdict([GUARDED], "Formal: companion someone/else#1"))
        self.assertFalse(verdict([GUARDED], "Formal: companion hiloopai/covalence"))
        self.assertFalse(verdict([GUARDED], "Formal: companion " + repo + "#0"))

    def test_companion_requires_a_live_model_diff(self):
        body = "Formal: companion hiloopai/covalence#54"
        for lookup in (Mock(return_value=[]), Mock(return_value=["formal/SPEC-DELTA.md"]),
                       Mock(side_effect=subprocess.CalledProcessError(1, "gh"))):
            self.assertFalse(spec_drift.check([GUARDED], body, CONFIG, ROOT, lookup)[0])
        with patch("subprocess.check_output", return_value="closed\n") as api:
            self.assertFalse(verdict([GUARDED], body))
            self.assertEqual(api.call_count, 1)

    def test_failure_says_what_to_do(self):
        passed, lines = spec_drift.check([GUARDED], "", CONFIG, ROOT)
        text = "\n".join(lines)
        self.assertFalse(passed)
        self.assertIn(GUARDED, text)
        self.assertIn("Formal: no semantic change —", text)
        self.assertIn("Formal: companion hiloopai/covalence#", text)


class Names(unittest.TestCase):
    def test_theorems_and_vectors_are_found(self):
        names = spec_drift.known_names(ROOT, CONFIG)
        self.assertIn("RefLaws.old_version_rejected", names)
        self.assertIn("old_version_rejected", names)
        self.assertIn("snapshot.json", names)
        self.assertIn("dual-cursor", names)


if __name__ == "__main__":
    unittest.main()
