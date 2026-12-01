"""Round-trip an NDJSON export through a persistent Covalence CAS."""
import argparse
import json
from pathlib import Path
from covalence import Cas, LeanExport
from covalence.lean import put_export, get_export

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("export", type=Path)
parser.add_argument("--cas", type=Path, required=True)
args = parser.parse_args()
export = LeanExport.from_ndjson(args.export.read_bytes())
cas = Cas.sqlite(args.cas)
root = put_export(cas, export)
recovered = get_export(cas, root)
assert recovered.to_ndjson() == export.to_ndjson()
print(json.dumps({"root": str(root), "declarations": json.loads(recovered.dependencies())}, indent=2))
