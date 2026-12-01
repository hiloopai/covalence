"""Exercise Covalence's graph API on existing Lean artifacts or a facts fixture."""
import argparse
import json
from pathlib import Path
from covalence import lean_graph as lg

parser = argparse.ArgumentParser(description=__doc__)
source = parser.add_mutually_exclusive_group(required=True)
source.add_argument("--project", type=Path, help="Built Silmaril or other Lake project")
source.add_argument("--facts", type=Path, help="lean-graph.facts.v1 fixture")
parser.add_argument("--db", required=True, type=Path)
parser.add_argument("--module", action="append", default=[])
parser.add_argument("--root", help="Declaration whose statement cone to report")
args = parser.parse_args()
if args.project:
    artifacts = args.project / ".lake/build/lib/lean"
    if not artifacts.is_dir():
        parser.error(f"no built artifacts at {artifacts}; build with the project's pinned toolchain first")
    stats = lg.extract(args.db, roots=[f"project={artifacts}"], only=args.module,
                       cache=args.db.parent / "facts-cache")
else:
    stats = lg.extract(args.db, facts=args.facts, only=args.module,
                       cache=args.db.parent / "facts-cache")
db = lg.open(args.db)
view = db.view()
result = {"extract": stats, "counts": db.counts(),
          "analyses": db.analyze(view, ["degree", "pagerank", "scc"])}
if args.root:
    result["cone"] = db.cone(args.root)
print(json.dumps(result, indent=2))
