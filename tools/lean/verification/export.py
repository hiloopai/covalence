#!/usr/bin/env python3
"""Build registered Lean records and export a deterministic verification database.

This inspects compiled declarations; it does not independently replay the kernel.
The metadata's reproduction commands are never executed. No third-party Python
packages or external disassembler are required.
"""

import argparse
import json
from pathlib import Path
import re
import shlex
import subprocess
import sys

from x86_emit import CASES, read_fixture, reviewed_modules

ROOT = Path(__import__("os").environ.get("SILMARIL_ROOT", Path.cwd())).resolve()
DEFAULT_MODULES = list(reviewed_modules().values())
DEFAULT_OUTPUT = ROOT / "verification/viewer/database.json"
SCHEMA = "silmaril.verification-database.v1"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def byte_sequence(value, label):
    require(isinstance(value, list) and all(type(byte) is int and 0 <= byte < 256
                                          for byte in value), f"{label}: invalid bytes")
    return bytes(value)


def validate_database(database):
    """Check the protocol and cross references, not the truth of Lean claims.

    The portable JSON Schema describes field types. These additional checks bind
    byte slices, block scopes and assumption IDs within a record, catching common
    exporter/viewer integration errors without confusing them with certificates.
    """
    require(isinstance(database, dict), "database must be an object")
    require(database.get("schema") == SCHEMA and database.get("schemaVersion") == 1,
            "unsupported verification database schema")
    require(isinstance(database.get("producer"), str) and
            isinstance(database.get("trust"), str), "missing export origin/trust description")
    require(isinstance(database.get("records"), list), "records must be an array")
    ids = set()
    for record in database["records"]:
        require(isinstance(record, dict), "record must be an object")
        for field in ("id", "declaration", "module", "title", "architecture", "metadataStatus"):
            require(isinstance(record.get(field), str) and record[field].strip(),
                    f"record {field} must be a nonempty string")
        require(record["id"] not in ids, f"duplicate record id: {record['id']}")
        ids.add(record["id"])
        require(isinstance(record.get("references"), dict), "missing declaration references")
        require(isinstance(record.get("claims"), list) and record["claims"], "missing claims")
        require(isinstance(record.get("assumptions"), list), "missing assumptions")
        explanation = record.get("explanation")
        if explanation is not None:
            require(explanation.get("isMetadata") is True and
                    isinstance(explanation.get("summary"), str), "invalid authored explanation")
            for field in ("preconditions", "guarantees"):
                require(isinstance(explanation.get(field), list) and
                        all(isinstance(item, str) and item.strip() for item in explanation[field]),
                        f"invalid explanation {field}")
        fixture_source = record.get("fixtureSource")
        if fixture_source is not None:
            require(isinstance(fixture_source, dict), "invalid fixture source")
            for field in ("path", "text", "compiler", "compileCommand", "status"):
                require(isinstance(fixture_source.get(field), str) and
                        fixture_source[field].strip(), f"invalid fixture source {field}")
            require(fixture_source.get("language") in ("c", "asm"),
                    "invalid fixture source language")
        assumptions = [assumption["id"] for assumption in record["assumptions"]]
        require(len(set(assumptions)) == len(assumptions), "duplicate assumption id")
        details = record.get("details")
        blocks = []
        if details is not None:
            require(record["architecture"] == "x86_64", "unexpected architecture adapter")
            code = details.get("code")
            raw = None
            if code is not None:
                raw = byte_sequence(code["bytes"], "code")
                require(code["hex"] == raw.hex() and code["length"] == len(raw),
                        "code length/hex mismatch")
            program = details.get("program")
            block_program = details.get("blocks")
            assembly = details.get("leanAssembly")
            if assembly is not None:
                require(isinstance(assembly.get("source"), str) and
                        isinstance(assembly.get("lean"), str) and
                        assembly.get("parseMatchesProgram") is True,
                        "invalid Lean assembly comparison")
                certificate = assembly.get("correspondenceTheorem")
                require(certificate is None or
                        certificate in {claim["theorem"] for claim in record["claims"]},
                        "assembly correspondence theorem is not in selected claims")
            blocks = block_program["blocks"] if block_program else []
            block_ids = [block["id"] for block in blocks]
            require(len(set(block_ids)) == len(block_ids), "duplicate block id")
            base = program["base"] if program else block_program["base"] if block_program else 0

            def check_instruction(instruction):
                address, size = instruction["address"], instruction["size"]
                require(type(address) is int and address >= 0 and type(size) is int and size > 0,
                        "invalid instruction address/size")
                require(isinstance(instruction["assembly"], str) and
                        isinstance(instruction["semanticIR"], str) and
                        instruction["assemblyIsDisplayOnly"] is True,
                        "assembly must be labelled display-only")
                if raw is not None:
                    require(base <= address and address + size <= base + len(raw),
                            "instruction outside code range")
                    expected = raw[address - base:address - base + size]
                    require(byte_sequence(instruction["bytes"], "instruction") == expected and
                            instruction["hex"] == expected.hex(), "instruction bytes/hex mismatch")

            if program:
                for instruction in program["instructions"]:
                    check_instruction(instruction)
            for block in blocks:
                require(block["instructions"], "empty basic block")
                for instruction in block["instructions"]:
                    check_instruction(instruction)
                require(block["start"] == block["instructions"][0]["address"] and
                        block["end"] == block["instructions"][-1]["address"] +
                        block["instructions"][-1]["size"], "block extent mismatch")
        block_ids = {block["id"] for block in blocks}
        for claim in record["claims"]:
            for field in ("theorem", "module", "type", "role"):
                require(isinstance(claim.get(field), str) and claim[field], f"missing claim {field}")
            require(isinstance(claim.get("axioms"), list) and
                    all(isinstance(axiom, str) for axiom in claim["axioms"]), "missing axioms")
            require(claim.get("containsSorry") == ("sorryAx" in claim["axioms"]),
                    "containsSorry differs from axiom report")
            require(claim.get("labelsAreMetadata") is True, "missing claim metadata boundary")
            require(set(claim["assumptions"]) <= set(assumptions), "unknown assumption reference")
            scope = claim["scope"]
            require(scope.get("kind") in ("function", "block"), "unknown claim scope")
            if scope["kind"] == "block":
                require(scope.get("id") in block_ids, f"unknown block scope: {scope.get('id')}")
    return database


def canonical(database):
    return json.dumps(database, indent=2, ensure_ascii=False, sort_keys=True) + "\n"


def run(command, *, capture=False):
    print("+ " + shlex.join(map(str, command)), file=sys.stderr, flush=True)
    try:
        return subprocess.run(command, cwd=ROOT, check=True, text=True,
                              stdout=subprocess.PIPE if capture else None)
    except subprocess.CalledProcessError as error:
        # Lean reports diagnostics on stdout, which successful JSON exports need
        # to capture. Preserve those diagnostics when the subprocess fails.
        if capture and error.stdout:
            print(error.stdout, file=sys.stderr, end="" if error.stdout.endswith("\n") else "\n")
        raise


def merge_databases(databases):
    merged = dict(databases[0], records=[])
    by_declaration = {}
    for database in databases:
        validate_database(database)
        require(all(merged[field] == database[field]
                    for field in ("schema", "schemaVersion", "producer", "trust")),
                "inconsistent export protocol")
        for record in database["records"]:
            declaration = record["declaration"]
            if declaration in by_declaration:
                require(by_declaration[declaration] == record,
                        f"inconsistent imported record: {declaration}")
                continue
            by_declaration[declaration] = record
            merged["records"].append(record)
    merged["records"].sort(key=lambda record: record["id"])
    return validate_database(merged)


def attach_fixture_sources(database):
    """Include retained compiler inputs for the reviewed example records.

    The Lean exporter supplies checked declarations; these source files and build
    commands come from the fixture manifests and are displayed as compiler input.
    """
    by_module = {module: case for case, module in reviewed_modules().items()}
    for record in database["records"]:
        case = by_module.get(record["module"])
        if case is None:
            continue
        manifest, _ = read_fixture(case)
        suffix = "s" if case == "call-add" else "c"
        path = f"verification/x86/{CASES[case][0]}.{suffix}"
        require(manifest.get("source") == path, "unexpected fixture source path")
        record["fixtureSource"] = {
            "path": path,
            "language": "asm" if suffix == "s" else "c",
            "text": (ROOT / path).read_text(),
            "compiler": manifest["compiler"],
            "compileCommand": manifest["compile_command"],
            "status": "Retained compiler input; behavior is checked against the Lean specification.",
        }
    return validate_database(database)


def export(modules, *, build=True):
    for module in modules:
        require(re.fullmatch(r"[A-Za-z_][A-Za-z_0-9]*(?:\.[A-Za-z_][A-Za-z_0-9]*)*", module),
                f"invalid module name: {module}")
    if build:
        run(["lake", "build", "--wfail", "Silmaril.Verification.Export", *modules])
    databases = []
    for module in modules:
        output = run(["lake", "env", "lean", "--run", "scripts/verification/Export.lean", module],
                     capture=True).stdout
        databases.append(json.loads(output))
    return attach_fixture_sources(merge_databases(databases))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("modules", nargs="*", help="compiled module names (default: three x86 examples)")
    parser.add_argument("--out", type=Path, default=DEFAULT_OUTPUT)
    parser.add_argument("--check", action="store_true", help="compare with retained JSON instead of writing")
    parser.add_argument("--no-build", action="store_true", help="inspect already-built modules")
    parser.add_argument("--validate-only", type=Path, help="check an existing JSON; does not load Lean")
    args = parser.parse_args()
    try:
        if args.validate_only:
            database = validate_database(json.loads(args.validate_only.read_text()))
            print(f"Validated protocol/cross references for {len(database['records'])} records; no theorem check")
            return 0
        database = export(args.modules or DEFAULT_MODULES, build=not args.no_build)
        text = canonical(database)
        if args.check:
            require(args.out.read_text() == text, f"{args.out}: stale export; run scripts/verification/export.py")
            print(f"Reproduced {len(database['records'])} records exactly; no independent kernel replay")
        else:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(text)
            print(f"Exported {len(database['records'])} records to {args.out}; no independent kernel replay")
    except (ValueError, KeyError, TypeError, AttributeError, IndexError, OSError,
            subprocess.CalledProcessError) as error:
        print(f"verification export: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
