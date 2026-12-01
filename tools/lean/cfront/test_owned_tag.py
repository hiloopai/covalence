#!/usr/bin/env python3
"""Check lossless Clang 21 ownedTagDecl support and fail-closed decoding."""

import argparse
import copy
import json
import os
from pathlib import Path
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]


def walk(node):
    if isinstance(node, dict):
        yield node
        for value in node.values():
            yield from walk(value)
    elif isinstance(node, list):
        for value in node:
            yield from walk(value)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--clang", default="clang")
    parser.add_argument("--cfront", default=str(ROOT / ".lake/build/bin/cfront"))
    parser.add_argument("--lean-path-file", type=Path)
    args = parser.parse_args()
    env = dict(os.environ)
    command = [args.cfront]
    if args.lean_path_file:
        env["LEAN_PATH"] = args.lean_path_file.read_text().strip()
        command = ["lean", "--run", str(ROOT / "tools/cfront/Cfront.lean")]
    with tempfile.TemporaryDirectory(prefix="cfront-owned-tag-") as temporary:
        source, path = Path(temporary) / "input.c", Path(temporary) / "input.json"
        source.write_text("typedef struct Payload { unsigned long x; } Payload;\n"
                          "unsigned long f(Payload *p) { return p->x; }\n")
        result = subprocess.run([args.clang, "-std=c11", "-nostdinc", "-Xclang",
                                 "-ast-dump=json", "-fsyntax-only", str(source)],
                                capture_output=True, text=True, check=True)
        original = json.loads(result.stdout)
        assert any("ownedTagDecl" in n for n in walk(original)), "Clang 21 fixture expected"

        def decode(tree):
            path.write_text(json.dumps(tree))
            return subprocess.run([*command, "decode", str(path)], env=env,
                                  capture_output=True, text=True, timeout=30)

        result = decode(original)
        assert result.returncode == 0, result.stderr
        assert json.loads(result.stdout) == original, "ownedTagDecl was lost"
        for malformed in [23, {"id": "x", "kind": "RecordDecl", "unknownSemanticPayload": 0}]:
            tree = copy.deepcopy(original)
            owner = next(n for n in walk(tree) if "ownedTagDecl" in n)
            owner["ownedTagDecl"] = malformed
            rejected = decode(tree)
            assert rejected.returncode == 3, rejected.stdout
        tree = copy.deepcopy(original)
        tree["inner"].append({"id": "unknown", "kind": "UnknownSemanticNode"})
        assert decode(tree).returncode == 3
    print("ownedTagDecl exact roundtrip and three fail-closed checks passed")


if __name__ == "__main__":
    main()
