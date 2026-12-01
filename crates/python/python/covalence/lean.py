"""Lean artifacts in files and Covalence stores.

Graph databases and analyses are available through ``covalence.lean_graph``.
Export parsing and dependency extraction do not check kernel correctness.
"""
from __future__ import annotations

import json
from pathlib import Path
from . import Cas, Cid, LeanExport, Value
from ._native import lean_olean_facts


def olean_facts(module: str, path: str | Path) -> dict:
    """Read local-module facts, including any sibling server and private parts.

    Use only trusted compiler artifacts: semantic decoding has no traversal
    budget yet and supports the tested Lean 4.35.0-rc4 layout.
    """
    path = Path(path)
    parts = [path] + [p for suffix in ("server", "private")
                     if (p := Path(f"{path}.{suffix}")).is_file()]
    return json.loads(lean_olean_facts(module, parts))


def put_export(cas: Cas, export: LeanExport) -> Cid:
    """Store a linked export's DRISL blocks and return its manifest CID."""
    root, blocks = export.to_dag()
    for key, data in blocks.items():
        # The export DAG uses DRISL with BLAKE3 links and block CIDs.
        actual = cas.put_value(Value.decode(data, profile="bdasl"), profile="bdasl")
        if str(actual) != key:
            raise ValueError("store returned a different block CID")
    return Cid(root)


def get_export(cas: Cas, root: Cid, *, max_bytes: int = 268435456,
               max_blocks: int = 4000000) -> LeanExport:
    """Fetch and verify a linked export within byte and block budgets.

    Limits bound collected output, not memory used internally by a store.
    """
    pending = [root]
    blocks: dict[str, bytes] = {}
    total = 0
    while pending:
        cid = pending.pop()
        if str(cid) in blocks:
            continue
        if len(blocks) >= max_blocks:
            raise ValueError("DAG exceeds block budget")
        fact = cas.get_fact(cid)
        if fact is None:
            raise KeyError(str(cid))
        data = fact.read_all()
        total += len(data)
        if total > max_bytes:
            raise ValueError("DAG exceeds byte budget")
        blocks[str(cid)] = data
        pending.extend(Value.decode(data, profile="bdasl").links())
    return LeanExport.from_dag(str(root), blocks, max_bytes=max_bytes)
