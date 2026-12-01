#!/usr/bin/env python3
"""Check a selected verification case without importing the whole library.

--check validates catalogue references and bundled RV64/x86 artifacts only.
--build additionally refreshes Lean modules and audits the named theorem roots.
Neither mode performs independent kernel replay or certifies release readiness.
"""

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys

from x86_emit import read_fixture, reviewed_modules

ROOT = Path(__import__("os").environ.get("SILMARIL_ROOT", Path.cwd())).resolve()
CATALOGUE = ROOT / "verification/cases.json"
NAME = re.compile(r"[A-Za-z_][A-Za-z_0-9]*(?:\.[A-Za-z_][A-Za-z_0-9]*)+")
FIELDS = {"id", "title", "module", "declarations", "support_modules", "riscv_artifact", "guide"}


def load_cases(path=CATALOGUE, root=ROOT):
    data = json.loads(path.read_text())
    if (set(data) != {"schema", "cases"}
            or data["schema"] != "silmaril.verification-cases.v1"
            or not isinstance(data["cases"], list) or not data["cases"]):
        raise ValueError("invalid verification catalogue")
    cases = {}
    for case in data["cases"]:
        if not isinstance(case, dict) or set(case) != FIELDS:
            raise ValueError("invalid case fields")
        ident = case["id"]
        if not isinstance(ident, str) or not re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", ident):
            raise ValueError("invalid case ID")
        if ident in cases:
            raise ValueError(f"duplicate case ID: {ident}")
        if not isinstance(case["title"], str) or not case["title"].strip():
            raise ValueError(f"{ident}: missing title")
        for field in ("declarations", "support_modules"):
            values = case[field]
            if not isinstance(values, list) or not all(isinstance(v, str) for v in values):
                raise ValueError(f"{ident}: invalid {field}")
            if len(set(values)) != len(values):
                raise ValueError(f"{ident}: duplicate {field}")
        if not case["declarations"]:
            raise ValueError(f"{ident}: no theorem roots")
        for name in [case["module"], *case["support_modules"], *case["declarations"]]:
            if not isinstance(name, str) or not NAME.fullmatch(name) or not name.startswith("Silmaril."):
                raise ValueError(f"{ident}: invalid Lean name: {name}")
        for module in [case["module"], *case["support_modules"]]:
            if not (root / (module.replace(".", "/") + ".lean")).is_file():
                raise ValueError(f"{ident}: missing module: {module}")
        guide = case["guide"]
        if not isinstance(guide, str):
            raise ValueError(f"{ident}: invalid guide")
        resolved = (root / guide).resolve()
        if not resolved.is_relative_to(root.resolve()) or not resolved.is_file():
            raise ValueError(f"{ident}: missing or external guide: {guide}")
        if case["riscv_artifact"] not in (None, "sum_u64", "copy_u64", "linux_sum"):
            raise ValueError(f"{ident}: unknown artifact")
        cases[ident] = case
    return cases


def run(command):
    print("+ " + " ".join(command), flush=True)
    subprocess.run(command, cwd=ROOT, check=True)


def check_x86_fixtures(cases, selected):
    """Bind selected catalogue entries to the same profiles used by the exporter.

    This checks identity and drift, not ELF extraction or theorem validity.
    The independently reviewed Lean wrappers remain the semantic boundary.
    """
    for profile, module in reviewed_modules().items():
        ident = "x86-" + profile
        if ident not in selected:
            continue
        case = cases[ident]
        if case["module"] != module or module + ".verified" not in case["declarations"]:
            raise ValueError(f"{ident}: catalogue differs from the reviewed x86 profile")
        read_fixture(profile)
        print(f"Verified retained ELF size, SHA-256 and profile references for {ident}.", flush=True)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--list", action="store_true", help="list cases; no proof check")
    action.add_argument("--check", action="store_true", help="check references and bundled artifacts; no Lean")
    action.add_argument("--build", action="store_true", help="also build and audit selected theorem roots")
    parser.add_argument("--case", action="append", help="case ID; repeat to select several (default: all)")
    args = parser.parse_args(argv)
    try:
        cases = load_cases()
        selected = list(dict.fromkeys(args.case or cases))
        unknown = set(selected) - cases.keys()
        if unknown:
            parser.error("unknown case(s): " + ", ".join(sorted(unknown)))
        if args.list:
            for ident in selected:
                print(f"{ident}: {cases[ident]['title']}")
            return 0
        check_x86_fixtures(cases, selected)
        artifacts = sorted({cases[i]["riscv_artifact"] for i in selected} - {None})
        for artifact in artifacts:
            run([sys.executable, "examples/riscv/verify_artifact.py", artifact])
        if artifacts:
            run([sys.executable, "specs/riscv/verify.py"])
            run([sys.executable, "specs/riscv/vendor.py", "verify"])
        print(f"Catalogue and bundled-artifact checks passed for {len(selected)} case(s).", flush=True)
        if not args.build:
            print("Lean build and theorem axiom audit were NOT run.")
            return 0
        modules = list(dict.fromkeys(m for i in selected
                                    for m in [cases[i]["module"], *cases[i]["support_modules"]]))
        run(["lake", "build", "--wfail", *modules])
        for ident in selected:
            case = cases[ident]
            print(f"Auditing {ident}", flush=True)
            run(["lake", "env", "lean", "-DwarningAsError=true", "--run",
                 "scripts/verification/Audit.lean", "scripts/axioms.json",
                 case["module"], *case["declarations"]])
        print("Selected Lean builds and theorem axiom audits passed. Independent replay was NOT run.")
        return 0
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        print(f"verification: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
