"""Full-text queries over immutable roots in a content-addressed store."""

from ._native import (
    Document,
    Hit,
    Merge,
    Position,
    Query,
    SearchEngine as Engine,
    SearchPolicy as Policy,
    SearchSnapshot as Snapshot,
    SegmentStore,
    Sort,
)

__all__ = [
    "Document", "Engine", "Hit", "Merge", "Policy", "Position", "Query",
    "SegmentStore", "Snapshot", "Sort",
]
