"""Hash, capture and copy Unix filesystem trees."""

import os
import typing
from typing import Literal

from ._native import (
    Cas,
    Cid,
    TreeSnapshot,
    Vfs,
    _tree_capabilities,
    _tree_copy,
    _tree_hash,
    _tree_restore,
    _tree_snapshot,
)

Path = str | os.PathLike[str]
Source = Path | Vfs | TreeSnapshot
Requirement = Literal["point-in-time"] | Literal["scan"]
Kind = Literal["file-bytes"] | Literal["tree-root"] | Literal["layout-manifest"]
PROFILE = "vc.cov.fs.x1.source.c20.f10"


class Identity(typing.NamedTuple):
    """A CID tagged as bytes, a tree root or a layout manifest."""

    kind: Kind
    cid: Cid
    consistency: str


class Receipt(typing.NamedTuple):
    """A local SQLite receipt with the first verified transfer's counts."""

    root: Cid
    consistency: str
    blocks: int
    bytes: int
    durability: Literal["local-sqlite-wal-full"]


def capabilities(source: Source, *, quiescent: bool = False) -> str:
    """Report the available capture guarantee, without reading the source."""
    return _tree_capabilities(source, quiescent)


def snapshot(
    source: Source, *, require: Requirement = "point-in-time", quiescent: bool = False
) -> TreeSnapshot:
    """Capture one directory in private scratch or verify an immutable Vfs.

    Strict capture raises UnsupportedError without an immutable source or an
    explicit promise that the whole host tree remains unchanged. A scan is
    always labelled non-point-in-time and a later capture cannot upgrade it.
    """
    return _tree_snapshot(source, require, quiescent)


def hash(
    path: Path, *, require: Requirement = "scan", quiescent: bool = False, layout: bool = False
) -> Identity:
    """Hash a directory or regular file without writing to a destination.

    Request layout=True for a multi-chunk file's manifest instead of its
    flat bytes. Directory hashing uses memory proportional to distinct blocks.
    """
    return Identity(*_tree_hash(path, require, quiescent, layout))


def copy_to(
    cas: Cas, source: Source, request_id: str, *, require: Requirement = "scan",
    quiescent: bool = False,
) -> Receipt:
    """Copy missing blocks to file-backed Cas.sqlite and verify the result.

    Retry the same request ID, source selector and capture options to recover
    the committed receipt, even if the source path moved. The saved closure
    must still verify in the destination; retry does not recapture or repair it.
    Use a new request ID to measure reuse; receipt metadata is not payload.
    Durability is local SQLite synchronization, not replication or retention.
    """
    return Receipt(*_tree_copy(cas, source, request_id, require, quiescent), "local-sqlite-wal-full")


def restore(source: Vfs | TreeSnapshot, path: Path) -> None:
    """Restore a verified tree into a new directory under a trusted parent.

    Restores bytes, raw names, symlinks and the owner execute bit. Files are
    0644 or 0755, directories 0755. A failed restore can leave partial output.
    """
    _tree_restore(source, path)
