#!/usr/bin/env python3
"""Print scoped Mathlib-cache roots after traversing first-party Lean imports.

The cache tool itself stops at first-party imports. Pass this script's output
to `lake exe cache get` instead of downloading every public Mathlib artifact.
This conservative source scanner is only a download optimization; Lean still
checks all imports. Unsupported syntax and unresolved non-toolchain roots fail.
"""
import argparse
from pathlib import Path
import re

# Cache.IO.isPartOfMathlibCache at the repository's pinned Mathlib revision.
CACHED_ROOTS = set("Mathlib Batteries BatteriesRecycling Aesop Cli ImportGraph "
                   "LeanSearchClient Plausible Qq ProofWidgets Archive "
                   "Counterexamples Wanted MathlibTest Requests OpenAIClient "
                   "Reap Canonical Duper Auto PremiseSelection Hammer".split())
TOOLCHAIN_ROOTS = {"Init", "Lean", "Std", "Lake"}
MODULE = re.compile(r"[A-Za-z_][\w.]*(?<!\.)\Z")


def imports(source):
    # Adapted from scripts/release/calladd_candidate.py: nested comments must
    # not turn documentation examples into dependency authorities.
    out, depth, i = [], 0, 0
    while i < len(source):
        if source.startswith('/-', i):
            depth += 1
            i += 2
        elif depth and source.startswith('-/', i):
            depth -= 1
            i += 2
        elif depth:
            if source[i] == '\n':
                out.append('\n')
            i += 1
        elif source.startswith('--', i):
            end = source.find('\n', i)
            i = len(source) if end < 0 else end
        else:
            out.append(source[i])
            i += 1
    if depth:
        raise ValueError('unclosed Lean comment')
    for line in ''.join(out).splitlines():
        match = re.fullmatch(r'\s*(?:(?:public|private|meta)\s+)*import\s+'
                             r'(?:all\s+)?([A-Za-z_][\w.]*)\s*', line)
        if match:
            yield match[1]
        elif re.match(r'\s*(?:(?:public|private|meta)\s+)*import\b', line):
            raise ValueError(f'unsupported import syntax: {line}')


def cache_roots(modules, source_roots):
    """Traverse local roots, return sorted direct cache-package imports."""
    visited, external = set(), set()

    def visit(module):
        if not MODULE.fullmatch(module) or '..' in module:
            raise ValueError(f'unsupported module name: {module}')
        if module in visited:
            return
        visited.add(module)
        paths = [root / (module.replace('.', '/') + '.lean') for root in source_roots]
        sources = [path for path in paths if path.is_file()]
        if len(sources) > 1:
            raise ValueError(f'ambiguous first-party module: {module}')
        if sources:
            for dependency in imports(sources[0].read_text()):
                visit(dependency)
        elif module.split('.')[0] in CACHED_ROOTS:
            external.add(module)
        elif module.split('.')[0] not in TOOLCHAIN_ROOTS:
            raise ValueError(f'unresolved import: {module}')

    for module in modules:
        visit(module)
    if not external:
        # Empty `cache get` means everything, so never emit an empty argument list.
        raise ValueError('no cache roots found; do not run unscoped cache get')
    return sorted(external)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source-root', action='append', type=Path, required=True)
    parser.add_argument('modules', nargs='+')
    args = parser.parse_args()
    try:
        for module in cache_roots(args.modules, args.source_root):
            print(module)
    except ValueError as error:
        parser.error(str(error))


if __name__ == '__main__':
    main()
