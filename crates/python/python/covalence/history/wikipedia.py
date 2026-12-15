"""Index the main-slot text of a MediaWiki export-0.11 bzip2 part."""

from dataclasses import dataclass

from covalence import Cas, _native

from . import Manifest, Projection


class Wikipedia:
    """Translate an entire part into one page/timeline and revision Prolly map."""

    input_schema, translation = _native._wiki_ids

    def derive(self, cas: Cas, data: bytes) -> Projection:
        """Parse the XML incrementally and store text as separately addressed blocks."""
        return _native._wiki_derive(cas, data)


@dataclass(frozen=True)
class Revision:
    """One indexed main-slot occurrence with None for unavailable text."""

    page: int
    revision: int
    parent: int | None
    timestamp: str
    xml_offset: int
    state: str
    text: bytes | None


def restore(cas: Cas, manifest: Manifest, page: int, revision: int) -> Revision:
    """Read an exact revision, raising KeyError if the index key is absent."""
    return _native._wiki_restore(cas, manifest, page, revision)


def page_at(cas: Cas, manifest: Manifest, page: int, utc: str) -> Revision | None:
    """Read the latest revision through UTC in this part, breaking ties by ID."""
    return _native._wiki_page_at(cas, manifest, page, utc)
