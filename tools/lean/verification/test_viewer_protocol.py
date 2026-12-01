"""Run the same byte-binding controls through the exporter and browser reader.

These are protocol consistency checks, not theorem checking or authentication of
the exported database. No Lean build, browser installation or npm package is used.
"""

import copy
import json
from pathlib import Path
import shutil
import subprocess
import unittest

import export

ROOT = Path(__import__("os").environ.get("SILMARIL_ROOT", Path.cwd())).resolve()
READER = ROOT / "verification/viewer/app.js"
NODE_READER = """
const fs = require('node:fs');
const {validateDatabase} = require(process.argv[1]);
const databases = JSON.parse(fs.readFileSync(0, 'utf8'));
const results = databases.map(database => {
  try {
    validateDatabase(database);
    return {accepted: true};
  } catch (error) {
    return {accepted: false, message: error.message};
  }
});
process.stdout.write(JSON.stringify(results));
"""


@unittest.skipUnless(shutil.which("node"), "Node is needed for cross-reader controls")
class ViewerProtocolTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.database = json.loads((ROOT / "verification/viewer/database.json").read_text())
        records = {record["id"]: record for record in cls.database["records"]}
        # Extra partial/non-x86 records still enter the full-database acceptance
        # control; only these known complete x86 fixtures supply byte mutations.
        cls.byte_fixtures = [records[f"Silmaril.X86.Verify.Generated.{name}"]
                             for name in ("CallAdd", "Md5Memcpy", "RightRot")]

    def assert_readers_agree(self, cases):
        result = subprocess.run(
            [shutil.which("node"), "-e", NODE_READER, str(READER)],
            input=json.dumps([database for _, database, _ in cases]),
            text=True, capture_output=True, check=True, timeout=30)
        browser_results = json.loads(result.stdout)
        self.assertEqual(len(browser_results), len(cases))
        for (name, database, expected), browser in zip(cases, browser_results):
            with self.subTest(control=name):
                try:
                    export.validate_database(database)
                    exporter_accepts = True
                except (ValueError, KeyError, TypeError, AttributeError, IndexError):
                    exporter_accepts = False
                self.assertEqual(exporter_accepts, expected, "exporter disposition")
                self.assertEqual(browser["accepted"], expected, browser.get("message"))

    def test_retained_records_and_supported_partial_views(self):
        cases = [("all retained records", self.database, True)]
        for record in self.byte_fixtures:
            # A synthetic layout control for relative byte slicing, not evidence
            # that a relocated binary satisfies the attached Lean statements.
            database = copy.deepcopy(self.database)
            single = copy.deepcopy(record)
            database["records"] = [single]
            for view in (single["details"]["program"], single["details"]["blocks"]):
                view["base"] += 4096
            single["details"]["program"]["end"] += 4096
            for instruction in single["details"]["program"]["instructions"]:
                instruction["address"] += 4096
            for block in single["details"]["blocks"]["blocks"]:
                block["start"] += 4096
                block["end"] += 4096
                for instruction in block["instructions"]:
                    instruction["address"] += 4096
            cases.append((f"{record['id']} synthetic nonzero base", database, True))
            for omitted in ("program", "blocks", "code"):
                database = copy.deepcopy(self.database)
                single = copy.deepcopy(record)
                database["records"] = [single]
                single["details"][omitted] = None
                if omitted == "blocks":
                    single["claims"] = [claim for claim in single["claims"]
                                        if claim["scope"]["kind"] == "function"]
                cases.append((f"{record['id']} without {omitted}", database, True))
            database = copy.deepcopy(self.database)
            single = copy.deepcopy(record)
            database["records"] = [single]
            single["details"] = None
            single["claims"] = [claim for claim in single["claims"]
                                if claim["scope"]["kind"] == "function"]
            cases.append((f"{record['id']} without x86 details", database, True))
        self.assert_readers_agree(cases)

    def test_both_instruction_views_remain_bound_to_each_records_code(self):
        cases = []
        for record in self.byte_fixtures:
            for view in ("program", "block"):
                for mutation in ("replacement", "outside", "empty", "display-only"):
                    database = copy.deepcopy(self.database)
                    single = copy.deepcopy(record)
                    database["records"] = [single]
                    details = single["details"]
                    instruction = (details["program"]["instructions"][0] if view == "program"
                                   else details["blocks"]["blocks"][0]["instructions"][0])
                    if mutation == "replacement":
                        # Mutually consistent bytes/hex must still match the code.
                        instruction["bytes"][0] ^= 1
                        instruction["hex"] = bytes(instruction["bytes"]).hex()
                    elif mutation == "outside":
                        instruction["address"] = details["program"]["base"] + details["code"]["length"]
                    elif mutation == "empty":
                        instruction["size"] = 0
                    else:
                        instruction["assemblyIsDisplayOnly"] = False
                    cases.append((f"{record['id']} {view} {mutation}", database, False))
        self.assert_readers_agree(cases)


if __name__ == "__main__":
    unittest.main()
