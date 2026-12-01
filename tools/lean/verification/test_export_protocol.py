"""Lean-free controls for the retained database protocol and internal links."""

import copy
import json
from pathlib import Path
import unittest

import export

ROOT = Path(__import__("os").environ.get("SILMARIL_ROOT", Path.cwd())).resolve()


class ExportProtocolTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.database = json.loads((ROOT / "verification/viewer/database.json").read_text())

    def test_retained_records_bind_bytes_scopes_and_actual_claim_reports(self):
        export.validate_database(self.database)
        records = {record["module"].rsplit(".", 1)[-1]: record
                   for record in self.database["records"]}
        self.assertEqual(set(records), {"RightRot", "Md5Memcpy", "CallAdd"})
        for name, code_size, block_count in [("RightRot", 37, 1), ("Md5Memcpy", 70, 4), ("CallAdd", 13, 3)]:
            with self.subTest(name=name):
                record = records[name]
                self.assertEqual(record["details"]["code"]["length"], code_size)
                blocks = record["details"]["blocks"]["blocks"]
                self.assertEqual(len(blocks), block_count)
                scopes = {claim["scope"]["id"] for claim in record["claims"]
                          if claim["scope"]["kind"] == "block"}
                self.assertEqual(scopes, {block["id"] for block in blocks})
                for claim in record["claims"]:
                    self.assertFalse(claim["containsSorry"])
                    self.assertLessEqual(set(claim["axioms"]), {"propext", "Classical.choice", "Quot.sound"})
                self.assertIn(record["module"] + ".verified", [claim["theorem"] for claim in record["claims"]])
                self.assertTrue(any(decl["name"].endswith(".Post")
                                    for decl in record["specificationDeclarations"]))
                self.assertTrue(record["explanation"]["proofMethod"].strip())
                self.assertTrue(any(claim["role"] == "entry-realizability"
                                    for claim in record["claims"]))
                assembly = record["details"]["leanAssembly"]
                self.assertEqual(assembly["sourceDeclaration"], record["references"]["assemblySource"])
                self.assertEqual(assembly["correspondenceTheorem"], record["module"] + ".assembly_checked")
                self.assertTrue(assembly["parseMatchesProgram"])
                source = record["fixtureSource"]
                self.assertEqual(source["text"], (ROOT / source["path"]).read_text())
                self.assertIn(source["path"], source["compileCommand"])

    def test_fixture_sources_are_optional_and_require_text(self):
        without_sources = copy.deepcopy(self.database)
        for record in without_sources["records"]:
            del record["fixtureSource"]
        export.validate_database(without_sources)
        self.assertEqual(export.attach_fixture_sources(without_sources), self.database)
        invalid = copy.deepcopy(self.database)
        invalid["records"][0]["fixtureSource"]["text"] = ""
        with self.assertRaisesRegex(ValueError, "fixture source text"):
            export.validate_database(invalid)

    def test_rejects_schema_duplicates_dangling_scopes_and_inconsistent_bytes(self):
        def schema(database):
            database["schemaVersion"] = 2

        def duplicate(database):
            database["records"].append(database["records"][0])

        def scope(database):
            database["records"][0]["claims"][0]["scope"] = {"kind": "block", "id": "absent"}

        def assumption(database):
            database["records"][0]["claims"][0]["assumptions"] = ["absent"]

        def instruction(database):
            database["records"][0]["details"]["program"]["instructions"][0]["bytes"][0] ^= 1

        def sorry(database):
            database["records"][0]["claims"][0]["containsSorry"] = True

        for mutate, message in [(schema, "unsupported"), (duplicate, "duplicate record"),
                                (scope, "unknown block"), (assumption, "unknown assumption"),
                                (instruction, "bytes/hex mismatch"), (sorry, "containsSorry")]:
            with self.subTest(control=mutate.__name__):
                database = copy.deepcopy(self.database)
                mutate(database)
                with self.assertRaisesRegex(ValueError, message):
                    export.validate_database(database)

    def test_retained_snapshot_uses_canonical_format(self):
        self.assertEqual(export.canonical(self.database),
                         (ROOT / "verification/viewer/database.json").read_text())

    def test_shared_imports_are_deduplicated_but_conflicting_records_are_rejected(self):
        self.assertEqual(export.merge_databases([self.database, self.database]), self.database)
        conflicting = copy.deepcopy(self.database)
        conflicting["records"][0]["title"] = "Different authored title"
        with self.assertRaisesRegex(ValueError, "inconsistent imported record"):
            export.merge_databases([self.database, conflicting])
        collision = copy.deepcopy(self.database)
        collision["records"][0]["declaration"] += "Distinct"
        with self.assertRaisesRegex(ValueError, "duplicate record id"):
            export.merge_databases([self.database, collision])


if __name__ == "__main__":
    unittest.main()
