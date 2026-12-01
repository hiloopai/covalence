#!/usr/bin/env python3
"""Reproduce the retained x86 ELF-to-Lean examples.

The default --check compares freshly generated source byte for byte with the
retained module. --write updates that module. Neither checks a theorem.
--build additionally builds the module, checks the independently fixed statement,
audits the theorem's transitive axioms and exercises Lean mutation rejections.
Independent kernel replay is left to CI.
"""

import argparse
import hashlib
import json
from pathlib import Path
import re
import shlex
import struct
import subprocess
import sys
import tempfile

ROOT = Path(__import__("os").environ.get("SILMARIL_ROOT", Path.cwd())).resolve()
RIGHT_ROT = bytes.fromhex(
    "55 48 89 e5 89 7d fc 89 75 f8 8b 45 fc 8b 4d f8 d3 e8 8b 55 "
    "fc b9 20 00 00 00 2b 4d f8 d3 e2 89 d1 09 c8 5d c3"
)
CASES = {
    "right-rot": ("right_rot", "right_rot", "RightRot", RIGHT_ROT),
    "md5-memcpy": ("md5_memcpy", "MD5_memcpy", "Md5Memcpy", bytes.fromhex(
        "55 48 89 e5 48 89 7d f8 48 89 75 f0 89 55 ec c7 45 e8 00 00 00 00 "
        "8b 45 e8 3b 45 ec 0f 83 22 00 00 00 48 8b 45 f0 8b 4d e8 8a 14 08 "
        "48 8b 45 f8 8b 4d e8 88 14 08 8b 45 e8 83 c0 01 89 45 e8 e9 d2 ff ff ff 5d c3")),
    "call-add": ("call_add", "call_add", "CallAdd", bytes.fromhex(
        "e8 01 00 00 00 c3 48 89 f8 48 01 f0 c3")),
}


def reviewed_modules():
    """The reviewed profile registry also selects the default record exports."""
    return {case: f"Silmaril.X86.Verify.Generated.{spec[2]}"
            for case, spec in CASES.items()}


def reproduction_command(case):
    command = "python3 scripts/verification/x86_emit.py --write"
    return command if case == "right-rot" else command + " --case " + case


def run(command, *, capture=False):
    print("+ " + shlex.join(map(str, command)), flush=True)
    return subprocess.run(command, cwd=ROOT, check=not capture,
                          capture_output=capture, text=True)


def read_fixture(case):
    stem, symbol, module, _ = CASES[case]
    manifest = json.loads((ROOT / f"verification/x86/{stem}.json").read_text())
    if manifest.get("schema") != "silmaril.x86-emission-fixture.v1":
        raise ValueError("unsupported x86 emission fixture schema")
    # This runner deliberately checks reviewed cases, rather than accepting
    # a manifest-provided namespace, output path or specification as authority.
    expected = {
        "artifact": f"verification/x86/{stem}.elf.hex",
        "symbol": symbol, "profile": case,
        "namespace": f"Silmaril.X86.Verify.Generated.{module}",
        "generated": f"Silmaril/X86/Verify/Generated/{module}.lean",
    }
    for field, value in expected.items():
        if manifest.get(field) != value:
            raise ValueError(f"unexpected fixture {field}: {manifest.get(field)!r}")
    digest = manifest.get("sha256", "")
    if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
        raise ValueError("fixture SHA-256 must be 64 lowercase hexadecimal characters")
    raw = bytes.fromhex((ROOT / manifest["artifact"]).read_text())
    if len(raw) != manifest.get("size") or hashlib.sha256(raw).hexdigest() != digest:
        raise ValueError("retained ELF does not match the manifest's size and SHA-256")
    return manifest, raw


def literal_span(source, declaration):
    """Locate only the generator's explicit byte literal, not surrounding code."""
    pattern = (rf"\bdef {re.escape(declaration)}\s*:[^\n]*?:=\s*"
               + (r"Array\.mk\s*" if declaration == "raw" else "")
               + r"\[([^\]]*)\]")
    matches = list(re.finditer(pattern, source))
    if len(matches) != 1:
        raise ValueError(f"expected one generated {declaration} byte literal")
    match = matches[0]
    tokens = [part.strip() for part in match.group(1).split(",") if part.strip()]
    if not all(re.fullmatch(r"(?:0x[0-9a-fA-F]+|[0-9]+)", part) for part in tokens):
        raise ValueError(f"unexpected token in generated {declaration} byte literal")
    values = bytes(int(part, 16 if part.startswith("0x") else 10) for part in tokens)
    return match.span(1), values


def replace_literal(source, declaration, value):
    (start, end), _ = literal_span(source, declaration)
    return source[:start] + ", ".join(f"0x{byte:02x}" for byte in value) + source[end:]


def check_generated_identity(source, manifest, raw, code):
    for declaration, expected in [("raw", raw), ("code", code),
                                  ("symbolName", manifest["symbol"].encode())]:
        _, actual = literal_span(source, declaration)
        if actual != expected:
            raise ValueError(f"generated {declaration} does not match the retained fixture")
    for declaration, digest in [("artifactSha256", manifest["sha256"]),
                                ("codeSha256", hashlib.sha256(code).hexdigest())]:
        if not re.search(rf'\bdef {declaration}\s*:\s*String\s*:=\s*"'
                         + re.escape(digest) + '"', source):
            raise ValueError(f"generated {declaration} metadata differs from the fixture")


def symbol_extent_offset(raw, wanted):
    """Locate a mutation only; this is not part of any extraction certificate."""
    header = struct.unpack_from("<16sHHIQQQIHHHHHH", raw)
    sections = [struct.unpack_from("<IIQQQQIIQQ", raw, header[6] + i * header[11])
                for i in range(header[12])]
    matches = []
    for table in sections:
        if table[1] != 2:
            continue
        strings_section = sections[table[6]]
        strings = raw[strings_section[4]:strings_section[4] + strings_section[5]]
        for offset in range(table[4], table[4] + table[5], 24):
            record = struct.unpack_from("<IBBHQQ", raw, offset)
            name = strings[record[0]:].split(b"\0", 1)[0]
            if name == wanted.encode():
                matches.append(offset + 16)
    if len(matches) != 1:
        raise ValueError("mutation fixture must have one named symbol")
    return matches[0]


def mutation_sources(source, raw, code, symbol):
    # The retained compiler fixture has one unique occurrence of its code. This
    # is a mutation location, not a second ELF parser or extraction certificate.
    code_offset = raw.find(code)
    if code_offset < 0 or raw.find(code, code_offset + 1) >= 0:
        raise ValueError("the mutation fixture must contain its code exactly once")
    changed_raw = bytearray(raw)
    changed_raw[code_offset] ^= 1
    yield "raw-opcode", replace_literal(source, "raw", changed_raw)
    changed_code = bytearray(code)
    changed_code[0] ^= 1
    yield "code-opcode", replace_literal(source, "code", changed_code)
    yield "symbol-name", replace_literal(source, "symbolName", b"missing_function")
    extent_offset = symbol_extent_offset(raw, symbol)
    if raw[extent_offset:extent_offset + 8] != len(code).to_bytes(8, "little"):
        raise ValueError("fixture symbol extent moved; review the mutation location")
    changed_extent = bytearray(raw)
    changed_extent[extent_offset:extent_offset + 8] = (len(code) - 1).to_bytes(8, "little")
    yield "symbol-extent", replace_literal(source, "raw", changed_extent)
    # Bypass Rust and corrupt the actual preparsed proposal. The independently
    # retained source and block certificates must reject these changes in Lean.
    size = re.search(r"(def program : X86\.Verify\.Program :=\n  ⟨0, #\[⟨0, .*?, )(\d+)(⟩)", source)
    if size is None:
        raise ValueError("generated instruction-array mutation location moved")
    yield "instruction-size", (source[:size.start(2)] + str(int(size.group(2)) + 1)
                               + source[size.end(2):])
    successors = re.search(r"def block_0 : X86\.Verify\.BasicBlock :=\n.*?\], (\[[^\]]*\])",
                           source, re.DOTALL)
    if successors is None:
        raise ValueError("generated block-successor mutation location moved")
    yield "block-successors", (source[:successors.start(1)] + "[.halt]"
                               + source[successors.end(1):])
    assembly = re.search(r'(def assemblySource : String := )("(?:[^"\\]|\\.)*")', source)
    if assembly is None:
        raise ValueError("generated assembly-source mutation location moved")
    # Change the literal consumed by the pure Lean parser while preserving the
    # macro expansion and instruction terms. Its correspondence proof must fail.
    original = json.loads(assembly.group(2))
    changed_assembly = "ret\n" + original
    yield "assembly-source", (source[:assembly.start(2)] + json.dumps(changed_assembly)
                              + source[assembly.end(2):])


def formal_checks(manifest, source, raw, code, temporary):
    module = manifest["namespace"]
    run(["lake", "build", "--wfail", module])
    run(["lake", "env", "lean", "-DwarningAsError=true",
         f"verification/x86/{module.rsplit('.', 1)[1]}Check.lean"])
    for declaration in ["verified", "program_source", "blocks_valid", "block_step_eq",
                        "assembly_expansion", "assembly_checked"]:
        run(["lake", "env", "lean", "-DwarningAsError=true", "--run",
             "scripts/verification/Audit.lean", "scripts/axioms.json", module,
             module + "." + declaration])
    # Compile the same temporary-path baseline before treating any failing
    # mutation as evidence. Missing imports or an invalid invocation must fail
    # the positive control, rather than produce misleading rejections.
    baseline = temporary / "Baseline.lean"
    baseline.write_text(source)
    run(["lake", "env", "lean", "-DwarningAsError=true", str(baseline)])
    for label, mutated in mutation_sources(source, raw, code, manifest["symbol"]):
        path = temporary / (label.replace("-", "_") + ".lean")
        path.write_text(mutated)
        result = run(["lake", "env", "lean", "-DwarningAsError=true",
                      "-DmaxHeartbeats=4000000", str(path)], capture=True)
        if result.returncode == 0:
            raise ValueError(f"Lean accepted the {label} mutation")
        output = result.stdout + result.stderr
        if "timeout" in output or "maximum recursion" in output or "error:" not in output or not any(
                marker in output for marker in ["Tactic", "tactic", "decide", "rfl"]):
            raise ValueError(f"{label} failed outside the expected proof check:\n{output}")
        print(f"Lean rejected {label} at its proof obligations.", flush=True)


def layout_checks(sil, artifact, manifest, temporary):
    """Compile each alternate emission path, in addition to retained `both`."""
    for layout in ["instructions", "blocks", "list-blocks"]:
        path = temporary / (layout + ".lean")
        run([sil, "decompile", "emit", str(artifact), "--symbol", manifest["symbol"],
             "--profile", manifest["profile"], "--layout", layout,
             "--namespace", manifest["namespace"], "--out", str(path),
             "--reproduction-command", "alternate-layout-check"])
        run(["lake", "env", "lean", "-DwarningAsError=true", str(path)])


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group()
    action.add_argument("--check", action="store_true", help="compare fresh output (default)")
    action.add_argument("--write", action="store_true", help="regenerate the retained Lean module")
    parser.add_argument("--build", action="store_true", help="also build, audit and run Lean mutation controls")
    parser.add_argument("--sil", default="sil", help="path to the freshly built sil executable")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--case", action="append", choices=CASES,
                           help="case to reproduce; repeat to select several (default: right-rot)")
    selection.add_argument("--all", action="store_true", help="reproduce all three reviewed cases")
    args = parser.parse_args(argv)
    try:
        for case in dict.fromkeys(CASES if args.all else args.case or ["right-rot"]):
            manifest, raw = read_fixture(case)
            code = CASES[case][3]
            with tempfile.TemporaryDirectory(prefix="sil-x86-emission-") as directory:
                temporary = Path(directory)
                artifact = temporary / (CASES[case][0] + ".o")
                generated = temporary / (CASES[case][2] + ".lean")
                artifact.write_bytes(raw)
                run([args.sil, "decompile", "emit", str(artifact), "--symbol", manifest["symbol"],
                     "--profile", manifest["profile"], "--namespace", manifest["namespace"],
                     "--out", str(generated), "--reproduction-command", reproduction_command(case)])
                source = generated.read_text()
                check_generated_identity(source, manifest, raw, code)
                retained = ROOT / manifest["generated"]
                if args.write:
                    retained.parent.mkdir(parents=True, exist_ok=True)
                    retained.write_text(source)
                    print(f"Updated {manifest['generated']}.", flush=True)
                elif not retained.is_file() or retained.read_bytes() != generated.read_bytes():
                    raise ValueError("generated Lean source differs; review `python3 "
                                     "scripts/verification/x86_emit.py --write`")
                else:
                    print("Retained ELF identity and exact source regeneration passed.", flush=True)
                if args.build:
                    formal_checks(manifest, source, raw, code, temporary)
                    layout_checks(args.sil, artifact, manifest, temporary)
                    print("Selected Lean proof, fixed statement, axiom audits, seven mutation controls "
                          "and four layouts passed. "
                          "Independent replay was NOT run.")
                else:
                    print("Lean build, theorem audit and formal mutation controls were NOT run.")
        return 0
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        print(f"x86 emission: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
