"""Look up exact WARC records in a bounded selection of Common Crawl CDXJ ranges."""

import collections.abc
from dataclasses import dataclass

from covalence import Cas, _native

from . import Manifest, Projection


@dataclass(frozen=True)
class CommonCrawl:
    """Index one complete gzip WARC member using its pinned CDX block and row."""

    cdx: bytes
    line: int  # zero-based line in decompressed CDXJ member
    filename: str
    offset: int
    input_schema, translation = _native._crawl_ids

    def derive(self, cas: Cas, data: bytes) -> Projection:
        """Check record framing, CDX identity and digests before publishing the index."""
        return _native._crawl_derive(cas, data, self.cdx, self.line, self.filename, self.offset)


@dataclass(frozen=True)
class Capture:
    """An exact decompressed record; payload is absent for an unresolved revisit."""

    utc: str
    record_id: str
    record: bytes
    state: str
    payload: bytes | None


def lookup(
    cas: Cas, manifests: collections.abc.Iterable[Manifest], url: str, utc: str
) -> Capture | None:
    """Find the latest exact URL at or before UTC, breaking ties by record ID."""
    result = _native._crawl_lookup(cas, manifests, url, utc)
    return None if result is None else Capture(*result)
