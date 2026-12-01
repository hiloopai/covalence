"""Lean event and CAS authority boundaries and graph extraction workflows."""
import json
from pathlib import Path
import tempfile
import unittest
from covalence import Cas, LeanExport
from covalence import lean_graph as lg
from covalence.lean import put_export, get_export

EXPORT = b'''{"meta":{"format":{"version":"3.1.0"}}}
{"str":{"pre":0,"str":"P"},"in":1}
{"sort":0,"ie":0}
{"axiom":{"name":1,"levelParams":[],"type":0,"isUnsafe":false}}
'''


class ExportTests(unittest.TestCase):
    def test_cas_roundtrip_and_missing_block(self):
        export = LeanExport.from_ndjson(EXPORT)
        cas = Cas.memory()
        root = put_export(cas, export)
        self.assertEqual(
            [json.loads(line) for line in get_export(cas, root).to_ndjson().splitlines()],
            [json.loads(line) for line in export.to_ndjson().splitlines()],
        )
        self.assertEqual(json.loads(export.dependencies())[0]["name"], ["P"])
        with self.assertRaises(KeyError):
            get_export(Cas.memory(), root)
        with self.assertRaises(ValueError):
            get_export(cas, root, max_bytes=1)
        with self.assertRaises(ValueError):
            LeanExport.from_ndjson(EXPORT.replace(b'"type":0', b'"type":999'))

    def test_axiom_approvals_require_a_trusted_closure_digest(self):
        trusted = LeanExport.from_ndjson(EXPORT)
        name = "P"
        approval = (name, trusted.axiom_closure_digest(name))
        changed = LeanExport.from_ndjson(
            EXPORT.replace(b'{"sort":0,"ie":0}', b'{"succ":0,"il":1}\n{"sort":1,"ie":0}'),
        )
        with tempfile.TemporaryDirectory() as directory:
            absent = Path(directory) / "nanoda"
            self.assertEqual(
                json.loads(trusted.check_nanoda(absent, "identity"))["status"], "rejected"
            )
            self.assertEqual(
                json.loads(changed.check_nanoda(absent, "identity", [approval]))["status"],
                "rejected",
            )
            with self.assertRaises(TypeError):
                trusted.check_nanoda(absent, "identity", [name])  # type: ignore[list-item]

    def test_dag_checks_claimed_cid(self):
        export = LeanExport.from_ndjson(EXPORT)
        root, blocks = export.to_dag()
        blocks[root] = b'\xf6'
        with self.assertRaises(ValueError):
            LeanExport.from_dag(root, blocks)


class GraphTests(unittest.TestCase):
    def test_extract_cache_views_and_analyses(self):
        fixture = Path(__file__).resolve().parents[3] / "crates/lean/graph/store/tests/fixtures/elgot.facts.json"
        with tempfile.TemporaryDirectory() as d:
            db_path = Path(d) / "graph.sqlite"
            cache = Path(d) / "cache"
            first = lg.extract(db_path, facts=fixture, cache=cache)
            self.assertEqual(first["modules"], 11)
            self.assertFalse(first["failed"])
            second = lg.extract(db_path, facts=fixture, cache=cache)
            self.assertEqual(second["unchanged"], 11)
            db = lg.open(db_path)
            view = db.view()
            self.assertGreater(len(view), 50)
            cols = view.nodes(numpy=False)
            self.assertEqual(len(cols["id"]), len(view))
            result = db.analyze(view, ["degree", "pagerank", "scc"])
            self.assertEqual(set(result), {"degree", "pagerank", "scc"})
            self.assertIn("nodes", json.loads(view.export("node-link")))
