"""Project ordered events and verify secondary indexes without accessing a store."""

import collections.abc as _abc
from dataclasses import dataclass
from typing import TypeAlias

from . import Cid, IntegrityError, Value
from ._native import Batch, encode_key

__all__ = [
    "Batch",
    "Entry",
    "Key",
    "ViewDefinition",
    "ViewIndex",
    "encode_key",
    "view_digest",
]

Key: TypeAlias = tuple[int | str | bytes, ...]
"""A secondary key before encoding."""


@dataclass(frozen=True, slots=True)
class Entry:
    """A row with its revision, content identifier and complete secondary index."""

    key: str
    revision: int
    value: bytes
    cid: Cid
    indexes: tuple[tuple[str, bytes], ...]


@dataclass(frozen=True, slots=True)
class ViewIndex:
    """Derive zero or more secondary keys from a row name and its exact bytes."""

    name: str
    keys: _abc.Callable[[str, bytes], _abc.Iterable[Key]]


def _raw_cid(value: bytes) -> Cid:
    return Cid.of(value, "sha256")


@dataclass(frozen=True, slots=True)
class ViewDefinition:
    """Declare deterministic index functions and the encoding of existing rows.

    Supply pure callbacks. The defaults use raw SHA-256 CIDs and encode_key.
    A row may emit the same key in different indexes. Repeated keys within
    an index produce a single posting.
    """

    indexes: tuple[ViewIndex, ...]
    encode: _abc.Callable[[Key], bytes] = encode_key
    identify: _abc.Callable[[bytes], Cid] = _raw_cid

    def __post_init__(self) -> None:
        names = {index.name for index in self.indexes}
        if "" in names or len(names) != len(self.indexes):
            raise ValueError("index names must be nonempty and unique")

    def _postings(self, key: str, value: bytes) -> tuple[tuple[str, bytes], ...]:
        postings = {
            (index.name, self.encode(parts))
            for index in self.indexes
            for parts in index.keys(key, value)
        }
        return tuple(sorted(postings))

    def entries(self, rows: _abc.Mapping[str, tuple[int, bytes]]) -> tuple[Entry, ...]:
        """Emit rows in name order, with postings sorted by index name and key."""
        result = []
        for key in sorted(rows):
            revision, value = rows[key]
            if type(revision) is not int or not 0 <= revision < 2**64:
                raise ValueError("expected an unsigned 64-bit revision")
            if type(key) is not str or type(value) is not bytes:
                raise TypeError("expected a string row name and bytes value")
            result.append(
                Entry(
                    key,
                    revision,
                    value,
                    self.identify(value),
                    self._postings(key, value),
                )
            )
        return tuple(result)

    def verify_entry(self, entry: Entry, *, key: str, revision: int, cid: Cid) -> None:
        """Check a row against an independent name, revision and CID.

        Raise IntegrityError on stale or corrupt bytes, a different identity,
        or missing, duplicate, extra or incorrectly ordered postings.
        """
        if (
            type(revision) is not int
            or not 0 <= revision < 2**64
            or entry.key != key
            or type(entry.value) is not bytes
            or type(entry.revision) is not int
            or entry.revision != revision
            or entry.cid != cid
            or self.identify(entry.value) != cid
        ):
            raise IntegrityError("row identity, revision or content mismatch")
        if entry.indexes != self._postings(key, entry.value):
            raise IntegrityError("secondary index mismatch")


def view_digest(entries: _abc.Iterable[Entry]) -> Cid:
    """Hash a complete projection in row order, rejecting duplicate row names.

    The SHA-256 CID covers each name, revision, value, CID bytes and ordered
    postings. Verify untrusted entries separately against their source.
    """
    ordered = sorted(entries, key=lambda entry: entry.key)
    if len({entry.key for entry in ordered}) != len(ordered):
        raise ValueError("duplicate row name")
    return Value(
        [
            (e.key, e.revision.to_bytes(8, "big"), e.value, bytes(e.cid), e.indexes)
            for e in ordered
        ]
    ).cid("sha256")
