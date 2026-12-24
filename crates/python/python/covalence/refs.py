"""Named heads: mutable names for immutable roots, moved by compare-and-swap."""

import builtins
import typing

from . import Cid
from ._native import (
    Head,
    MemoryRefs,
    NativeRefs,
    RefConflictError,
    S3Refs,
    SqliteRefs,
)

__all__ = [
    "Head",
    "MemoryRefs",
    "NativeRefs",
    "RefConflictError",
    "Refs",
    "S3Refs",
    "SqliteRefs",
]


class Refs(typing.Protocol):
    """Names for immutable roots, moved by compare-and-swap.

    Each write is one atomic step. A write whose condition does not hold changes
    nothing and raises RefConflictError with the head that it found. A version
    is never used twice for a name, even if the name is deleted and created
    again, so a writer that holds an old version cannot overwrite newer work.

    Calls block. After StoreError a write may have been applied. Read the name
    again before you decide what to do.

    A ref does not check that its root is stored. Store and flush every block
    of a root before you publish it.
    """

    def get(self, name: str, /) -> Head | None:
        """Return the head of a name, or None if it was never created or is deleted."""
        ...

    def create(self, name: str, root: Cid, /) -> Head:
        """Point a name at root if it has no head, and return the new head."""
        ...

    def compare_and_swap(self, name: str, expected: str, root: Cid, /) -> Head:
        """Point a name at root if it is at version expected, and return the new head."""
        ...

    def delete(self, name: str, expected: str, /) -> None:
        """Remove the head of a name if it is at version expected."""
        ...

    def list(
        self, prefix: str = "", /, *, after: str = "", limit: int = 1000
    ) -> builtins.list[tuple[str, Head]]:
        """Return the first heads under a prefix, in byte order of their names.

        Pass the last name as after to continue. Fewer heads than limit means
        that there are no more. Pages are not a snapshot of concurrent writes.
        """
        ...
