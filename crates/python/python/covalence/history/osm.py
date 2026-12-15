"""Query OpenStreetMap history archives and regional replication cuts."""

from dataclasses import dataclass

from covalence import Cas, _native
from covalence._native import _osm_bbox as bbox
from covalence._native import _osm_history as history
from covalence._native import _OsmArchive as Archive

from . import Projection

_pbf = _native._osm_pbf

__all__ = [
    "Archive",
    "HistorySpatial",
    "MissingReferenceError",
    "ObjectState",
    "Osm",
    "OsmHistory",
    "SequenceError",
    "Snapshot",
    "Spatial",
    "Version",
    "bbox",
    "history",
]


@dataclass(frozen=True)
class Osm:
    """Project one pinned regional baseline or change at its published sequence and UTC."""

    feed: str
    sequence: int
    utc: str
    baseline: bool
    translation = _native._osm_translation

    @property
    def input_schema(self) -> str:
        """Name the wire format expected for this part."""
        return _native._osm_schema(self.baseline)

    def derive(self, cas: Cas, data: bytes) -> Projection:
        """Index observed versions and source ordinals. PBF reads require osmium-tool."""
        return _native._osm_derive(cas, data, self.feed, self.sequence, self.utc, self.baseline)


class SequenceError(ValueError):
    """Report the expected and received sequence for an invalid regional cut chain."""

    def __init__(self, reason: str, expected: int | None, received: int | None) -> None:
        """Record the failed sequence check and its positions."""
        self.reason = reason
        self.expected = expected
        self.received = received
        super().__init__(f"{reason} (expected {expected}, received {received})")


@dataclass(frozen=True)
class Version:
    """One observed object state, with its position in the raw baseline or change."""

    version: int
    timestamp: str
    visible: bool
    geometry: list[int] | list[list[str | int]] | None
    tags: list[list[str]]
    ordinal: int
    raw_root: str


@dataclass(frozen=True)
class OsmHistory:
    """Index one bounded zlib PBF history through the source's declared UTC cutoff."""

    through: str
    input_schema, translation = _native._osm_archive_ids

    def derive(self, cas: Cas, data: bytes) -> Projection:
        """Keep each observed version and index it for point reads and scans."""
        return _native._osm_derive_archive(cas, data, self.through)


@dataclass(frozen=True)
class ObjectState:
    """An observed visible or deleted version, an absent object, or an uncertain gap.

    States are `visible`, `deleted`, `absent`, and `version-gap`. A gap carries
    the inclusive range of missing version numbers and no object data.
    """

    state: str
    observed: Version | None = None
    gap: tuple[int, int] | None = None


class MissingReferenceError(ValueError):
    """Report a live way or relation whose target cannot be resolved at the query time."""

    def __init__(self, source: tuple[str, int], target: tuple[str, int], state: str) -> None:
        """Record the referring object, target, and target's `ObjectState` status."""
        self.source = source
        self.target = target
        self.state = state
        super().__init__(f"{source} refers to {target}: {state}")


@dataclass(frozen=True)
class Snapshot:
    """Visible versions, unresolved references, and uncertain objects at one time."""

    objects: dict[tuple[str, int], Version]
    missing: list[MissingReferenceError]
    gaps: dict[tuple[str, int], tuple[int, int]]

    def require_references(self) -> None:
        """Raise the first `MissingReferenceError` if any live reference is unresolved."""
        if self.missing:
            raise self.missing[0]


@dataclass(frozen=True)
class HistorySpatial:
    """Live node and way versions in bounds, with coordinates and reference diagnostics.

    `vertices` lists positions in way-node order; null positions have unresolved
    targets. `missing` and `gaps` report uncertainty across the full snapshot.
    """

    nodes: dict[int, Version]
    ways: dict[int, Version]
    vertices: dict[int, list[list[int] | None]]
    missing: list[MissingReferenceError]
    gaps: dict[tuple[str, int], tuple[int, int]]


@dataclass(frozen=True)
class Spatial:
    """Matching IDs and unresolved (way, node) references at a published cut."""

    nodes: list[int]
    ways: list[int]
    missing: list[tuple[int, int]]
