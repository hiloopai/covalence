"""Project ordered events and verify secondary indexes without accessing a store."""

import collections.abc as _abc
import typing as _typing
from dataclasses import dataclass, field

from . import Cid, Value
from ._native import Batch, _fold_revisions, encode_key

__all__ = [
    "Batch",
    "Entry",
    "Key",
    "Revision",
    "ViewDefinition",
    "ViewIndex",
    "encode_key",
    "fold_revisions",
    "view_digest",
]

Key: _typing.TypeAlias = tuple[int | str | None, ...]
"""A secondary key before encoding."""


_Field = _typing.TypeVar("_Field")
_Fields = tuple[str, ...]
_Doc = _abc.Mapping[str, object]


def _lookup(doc: _Doc, path: str) -> object:
    root, *rest = path.split(".")
    value = doc.get(root)
    for name in rest:
        if not isinstance(value, dict):
            return None
        value = value.get(name)
    return value


@dataclass(frozen=True, slots=True)
class ViewIndex:
    """Index dotted paths, optionally expanding one of them over a list or tuple.

    A missing path or a non-dict intermediate produces None. Only present
    uses literal top-level membership. All predicates must hold.
    """

    fields: _Fields
    present: _Fields | None = None
    non_null: _Fields | None = None
    null: _Fields | None = None
    truthy: _Fields | None = None
    each: str | None = None

    def __post_init__(self) -> None:
        if self.each is not None and self.each not in self.fields:
            raise ValueError("each must be in fields")

    def admits(self, doc: _Doc) -> bool:
        """Check membership, non-null, null and truth predicates together."""
        return (
            all(k in doc for k in self.present or ())
            and all(_lookup(doc, k) is not None for k in self.non_null or ())
            and all(_lookup(doc, k) is None for k in self.null or ())
            and all(_lookup(doc, k) for k in self.truthy or ())
        )

    def encode(self, key: Key) -> bytes:
        """Encode a query key, requiring one part per field, including nulls."""
        if len(key) != len(self.fields):
            raise ValueError("wrong index key length")
        return encode_key(key)

    def values(self, doc: _Doc) -> tuple[bytes, ...]:
        """Emit keys in expansion order, preserving duplicates.

        An admitted document must supply a list or tuple for each expansion.
        Every occurrence of the expanded field uses the same item.
        """
        if not self.admits(doc):
            return ()
        if self.each is None:
            parts = tuple(_lookup(doc, name) for name in self.fields)
            return (self.encode(_typing.cast(Key, parts)),)
        items = _lookup(doc, self.each)
        if not isinstance(items, (list, tuple)):
            raise TypeError("each requires a list or tuple")
        keys = []
        for item in items:
            parts = tuple(
                item if name == self.each else _lookup(doc, name)
                for name in self.fields
            )
            keys.append(self.encode(_typing.cast(Key, parts)))
        return tuple(keys)


@dataclass(frozen=True, slots=True)
class ViewDefinition:
    """Declare a projection and the indexes over its projected documents.

    A nonempty select must keep the top-level roots of all indexed fields
    and index predicates. Apply project before computing entries.
    """

    id: str
    topics: _Fields
    indexes: dict[str, ViewIndex] = field(default_factory=dict)
    present: _Fields | None = None
    select: _Fields | None = None
    text: _Fields | str | None = None
    reducer: int = 0

    def __post_init__(self) -> None:
        if not isinstance(self.topics, tuple) or not self.topics:
            raise ValueError("topics must be nonempty")
        if self.select:
            for index in self.indexes.values():
                for paths in (
                    index.fields,
                    index.present,
                    index.non_null,
                    index.null,
                    index.truthy,
                ):
                    for path in paths or ():
                        root = path.partition(".")[0]
                        if root not in self.select:
                            raise ValueError(
                                f"select omits index or predicate root {root!r}"
                            )

    @property
    def name(self) -> str:
        """Return the checkpoint name, omitting index predicates and expansion."""
        contract: dict[str, object] = {
            "id": self.id,
            "topics": self.topics,
            "indexes": {name: key.fields for name, key in self.indexes.items()},
            "present": self.present,
            "select": self.select,
            "reducer": self.reducer,
        }
        if self.text is not None:
            contract["text"] = self.text
        return f"{self.id}@{Value(contract).cid().digest.hex()[:12]}"

    def project(self, doc: dict[str, _Field] | None) -> dict[str, _Field] | None:
        """Require non-null top-level fields, then keep selected fields that exist."""
        if doc is None or any(doc.get(name) is None for name in self.present or ()):
            return None
        if self.select:
            return {name: doc[name] for name in self.select if name in doc}
        return doc

    def entries(self, doc: _Doc | None) -> set[tuple[str, bytes]]:
        """Return unique index postings for a projected document."""
        if doc is None:
            return set()
        return {
            (name, value)
            for name, key in self.indexes.items()
            for value in key.values(doc)
        }

    def verify_entry(self, index: str, value: bytes, doc: _Doc) -> bool:
        """Check that the named index emits the exact bytes for this document."""
        return index in self.indexes and value in self.indexes[index].values(doc)


_Event = _typing.TypeVar("_Event")
_Projection = _typing.TypeVar("_Projection")


@dataclass(frozen=True, slots=True)
class Revision(_typing.Generic[_Event]):
    """An event with its position and the subject and topic it affects."""

    position: int
    subject: str
    topic: str
    event: _Event


def fold_revisions(
    rows: _abc.Iterable[Revision[_Event]],
    through: _abc.Mapping[str, int],
    supersede_key: _abc.Callable[[_Event], _abc.Hashable | None],
    extract: _abc.Callable[
        [list[Revision[_Event]]], _abc.Sequence[tuple[int, _Projection] | None]
    ],
) -> list[_Projection]:
    """Select the newest applicable projection per group in log order.

    Skip positions through each subject's checkpoint (default zero). Group
    by subject, topic and supersede key, substituting the position for None.
    Each round calls extract with one candidate per remaining group. Return
    an (origin, projection) pair or None for each candidate. Missing or
    already applied projections retry older revisions. Origins must be
    positive and at most the event position.
    """
    candidates = []
    groups: dict[tuple[str, str, _abc.Hashable], int] = {}
    plan = []
    for row in rows:
        checkpoint = through.get(row.subject, 0)
        if row.position <= checkpoint:
            continue
        key = supersede_key(row.event)
        group = (row.subject, row.topic, row.position if key is None else key)
        plan.append((row.position, checkpoint, groups.setdefault(group, len(groups))))
        candidates.append(row)

    def evaluate(offsets: list[int]) -> _abc.Sequence[tuple[int, _Projection] | None]:
        return extract([candidates[i] for i in offsets])

    return _fold_revisions(plan, evaluate)


@dataclass(frozen=True, slots=True)
class Entry:
    """One row for a replay digest, with its revision, CID and sorted postings."""

    key: str
    revision: int
    value: bytes
    cid: Cid
    indexes: tuple[tuple[str, bytes], ...]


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
