"""Store and read release-scoped Wikipedia histories with bounded text deltas."""

import typing
from dataclasses import dataclass

from covalence import Cas, Cid, _native

from . import Source
from .wikipedia import Revision

__all__ = ["Release", "ingest"]


@dataclass(frozen=True)
class Release:
    """One pinned part and its checked, content-addressed release manifest."""

    cid: Cid
    source: Source
    previous: Cid | None
    history: Cid
    checkpoint_interval: int
    pages: int
    revisions: int

    @classmethod
    def open(cls, cas: Cas, cid: Cid) -> typing.Self:
        """Read a v2 release manifest by CID through the supplied store."""
        return cls(*_native._wiki_open(cas, cid))

    def restore(self, cas: Cas, page: int, revision: int) -> Revision:
        """Read a revision from this release, raising KeyError if it is absent."""
        return _native._wiki_restore(cas, self, page, revision)

    def page_at(self, cas: Cas, page: int, utc: str) -> Revision | None:
        """Read this release's latest revision at or before UTC, breaking ties by ID."""
        return _native._wiki_page_at(cas, self, page, utc)


def ingest(
    cas: Cas,
    source: Source,
    data: bytes,
    *,
    previous: Cid | None = None,
    checkpoint_interval: int | None = None,
) -> Release:
    """Check and index a complete export, returning its v2 release manifest.

    Pass the prior release CID to reuse identical revisions from the same store.
    The interval defaults to 16 for the first release and is inherited thereafter.
    An interval of one stores full text only. Replaying a pinned input after an
    interruption reuses durable blocks and yields the same manifest.
    """
    return Release(*_native._wiki_ingest(cas, source, data, previous, checkpoint_interval))
