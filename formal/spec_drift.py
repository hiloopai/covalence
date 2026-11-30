#!/usr/bin/env python3
"""Fail a pull request that changes modelled behaviour without a model update.

A pull request that changes a guarded path (see ``spec-drift.toml``) must do
one of three things:

* change a file under one of the model paths;
* say ``Formal: no semantic change — <theorem or vector suite>`` in its
  description, naming a theorem or a vector file that exists in this checkout;
* say ``Formal: companion <owner>/<repo>#<number>`` in its description, naming
  a pull request in an allowed repository that carries the model update.

Usage::

    spec_drift.py --files changed.txt --body body.md [--config spec-drift.toml]

``changed.txt`` has one changed path per line (for a rename, both names).
Exit status 0 means the pull request passes, 1 that it does not, 2 that the
check itself could not run.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

DASHES = "—–:-"
NO_CHANGE = re.compile(
    r"^\s*(?:[-*]\s*)?(?:\*\*)?Formal:(?:\*\*)?\s*no semantic change\s*[" + DASHES + r"]+\s*(?P<what>\S.*)$",
    re.IGNORECASE | re.MULTILINE,
)
COMPANION = re.compile(
    r"^\s*(?:[-*]\s*)?(?:\*\*)?Formal:(?:\*\*)?\s*companion\s+"
    r"(?:https://github\.com/)?(?P<repo>[\w.-]+/[\w.-]+)(?:#|/pull/)(?P<number>\d+)\b",
    re.IGNORECASE | re.MULTILINE,
)
HTML_COMMENT = re.compile(r"<!--.*?-->", re.DOTALL)
THEOREM = re.compile(r"^\s*(?:private\s+|protected\s+)?theorem\s+([A-Za-z_][\w.']*)", re.MULTILINE)
NAMESPACE = re.compile(r"^namespace\s+([\w.]+)", re.MULTILINE)
NAME = re.compile(r"[A-Za-z_][\w.'/-]*")


def glob_to_regex(pattern: str) -> re.Pattern[str]:
    """Translate a path glob. ``*`` and ``?`` stay inside one path segment;
    ``**`` crosses segments, and ``**/`` also matches no segment at all."""
    out = []
    i = 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            out.append("(?:.*/)?")
            i += 3
        elif pattern.startswith("**", i):
            out.append(".*")
            i += 2
        elif pattern[i] == "*":
            out.append("[^/]*")
            i += 1
        elif pattern[i] == "?":
            out.append("[^/]")
            i += 1
        else:
            out.append(re.escape(pattern[i]))
            i += 1
    return re.compile("".join(out) + r"\Z")


def matches(path: str, patterns: list[str]) -> bool:
    """Whether a path matches any of the globs."""
    return any(glob_to_regex(pattern).match(path) for pattern in patterns)


@dataclass
class Config:
    """The contents of ``spec-drift.toml``."""

    guards: list[dict]
    models: list[str]
    exempt: list[str]
    companions: list[str]
    lean: list[str]
    vectors: list[str]

    @classmethod
    def load(cls, path: Path) -> "Config":
        data = tomllib.loads(path.read_text(encoding="utf-8"))
        claims = data.get("claims", {})
        return cls(
            guards=data["guard"],
            models=data["models"]["paths"],
            exempt=data.get("exempt", {}).get("paths", []),
            companions=claims.get("companions", []),
            lean=claims.get("lean", []),
            vectors=claims.get("vectors", []),
        )


def known_names(root: Path, config: Config) -> set[str]:
    """Theorem names (short and qualified) and vector file names in the checkout."""
    names: set[str] = set()
    for directory in config.lean:
        for source in sorted((root / directory).glob("*.lean")):
            text = source.read_text(encoding="utf-8")
            namespaces = NAMESPACE.findall(text)
            for theorem in THEOREM.findall(text):
                names.add(theorem)
                names.update(f"{namespace}.{theorem}" for namespace in namespaces)
    for directory in config.vectors:
        for vector in sorted((root / directory).glob("*.json")):
            names.update({vector.name, vector.stem, f"{directory}/{vector.name}"})
    return names


def claim_names(what: str) -> set[str]:
    """The identifiers a claim mentions, without Markdown punctuation."""
    cleaned = what.replace("`", " ").replace("*", " ")
    names = {name.rstrip(".,;:)") for name in NAME.findall(cleaned)}
    return names | {name.rsplit("/", 1)[-1] for name in names}


def companion_files(repo: str, number: str) -> list[str]:
    """List files present in the companion diff, using the caller's read access."""
    path = f"repos/{repo}/pulls/{number}"
    # The pull-specific endpoint excludes issues. A closed, unmerged change
    # cannot carry the update. Never treat an HTTP/permission error as proof.
    state = subprocess.check_output(["gh", "api", path, "--jq",
                                     'if .merged then "merged" else .state end'], text=True).strip()
    if state not in ("open", "merged"):
        return []
    return subprocess.check_output(["gh", "api", "--paginate", f"{path}/files?per_page=100", "--jq",
                                    '.[] | select(.status != "removed") | .filename'], text=True).splitlines()


def check(files: list[str], body: str, config: Config, root: Path, lookup=companion_files) -> tuple[bool, list[str]]:
    """Decide one pull request. Returns the verdict and the lines to print."""
    guarded: dict[str, list[str]] = {}
    for path in files:
        if matches(path, config.exempt):
            continue
        for guard in config.guards:
            if matches(path, guard["paths"]):
                guarded.setdefault(guard["area"], []).append(path)
                break
    if not guarded:
        return True, ["No guarded path changed."]

    lines = ["Guarded paths changed:"]
    for area, paths in guarded.items():
        lines.append(f"  {area}: " + ", ".join(sorted(set(paths))))

    touched = sorted(path for path in files if matches(path, config.models))
    if touched:
        return True, lines + ["Model paths changed: " + ", ".join(touched)]

    text = HTML_COMMENT.sub("", body)
    companion = COMPANION.search(text)
    if companion:
        repo = companion.group("repo")
        number = companion.group("number")
        if repo not in config.companions or int(number) < 1:
            return False, lines + [f"Invalid companion: {repo}#{number}"]
        try:
            paths = lookup(repo, number)
        except (OSError, subprocess.CalledProcessError):
            return False, lines + [f"Cannot verify companion {repo}#{number}; check the PR and read access."]
        model = sorted(path for path in paths if matches(path, config.models))
        if not model:
            return False, lines + [f"No model update in open or merged companion {repo}#{number}."]
        return True, lines + [f"Companion model change: {repo}#{number}: " + ", ".join(model)]

    claim = NO_CHANGE.search(text)
    if claim:
        what = claim.group("what").strip()
        if not (config.lean or config.vectors):
            return True, lines + [f"Declared no semantic change, covered by: {what}"]
        found = sorted(claim_names(what) & known_names(root, config))
        if found:
            return True, lines + ["Declared no semantic change, covered by: " + ", ".join(found)]
        lines.append(f"'{what}' names no theorem or vector file in this checkout.")

    lines += [
        "",
        "This pull request changes behaviour the formal models describe. Do one of:",
        "  1. update the model in " + ", ".join(config.models) + " (and add a line to formal/SPEC-DELTA.md);",
        "  2. add this line to the description, naming an existing theorem or vector file:",
        "       Formal: no semantic change — <theorem or vector suite>",
        "  3. add this line, naming the pull request that updates the model:",
        "       Formal: companion " + (config.companions[0] if config.companions else "<owner>/<repo>") + "#<number>",
    ]
    return False, lines


def main(argv: list[str] | None = None) -> int:
    here = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--files", required=True, type=Path, help="changed paths, one per line")
    parser.add_argument("--body", required=True, type=Path, help="the pull request description")
    parser.add_argument("--config", type=Path, default=here / "spec-drift.toml")
    parser.add_argument("--root", type=Path, default=here.parent, help="the checkout root")
    args = parser.parse_args(argv)
    try:
        config = Config.load(args.config)
        files = [line.strip() for line in args.files.read_text(encoding="utf-8").splitlines() if line.strip()]
        body = args.body.read_text(encoding="utf-8")
    except (OSError, KeyError, tomllib.TOMLDecodeError) as error:
        print(f"spec-drift: cannot run: {error}", file=sys.stderr)
        return 2
    passed, lines = check(files, body, config, args.root)
    print("\n".join(lines))
    print("spec-drift: " + ("ok" if passed else "FAILED"))
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
