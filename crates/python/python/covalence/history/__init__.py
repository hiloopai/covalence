"""Import and verify one immutable source part and its derived CAS indexes."""

import re
from dataclasses import dataclass, fields
from hashlib import sha256
import typing

from covalence import Cas, Cid, Value


def _object(value, cls):
    if type(value) is not dict or value.keys() != {f.name for f in fields(cls)}:
        raise ValueError(f'expected the v1 {cls.__name__} fields')
    return value


def _string(value):
    if type(value) is not str:
        raise ValueError('expected a string')
    return value


def _count(value):
    if type(value) is not int or value < 0:
        raise ValueError('expected a nonnegative integer')


@dataclass(frozen=True)
class Source:
    """Identify a compressed or uncompressed upstream part by its exact bytes."""

    upstream: str
    version: str
    size: int
    sha256: str
    attribution: str

    def _validate(self):
        for text in (self.upstream, self.version, self.attribution):
            _string(text)
        _count(self.size)
        if not re.fullmatch('[0-9a-f]{64}', _string(self.sha256)):
            raise ValueError('expected a lowercase SHA-256 digest')

    def check(self, data: bytes) -> None:
        """Reject bytes that differ from the independently supplied pin."""
        self._validate()
        if len(data) != self.size or sha256(data).hexdigest() != self.sha256:
            raise ValueError("source size or SHA-256 differs from pin")


@dataclass(frozen=True)
class Projection:
    """Name the derived roots and the adapter's completed-part cursor."""

    roots: dict[str, str]
    cursor: dict[str, str | int]

    def _validate(self):
        if type(self.roots) is not dict or type(self.cursor) is not dict:
            raise ValueError('expected roots and cursor objects')
        for name, cid in self.roots.items():
            _string(name)
            Cid.from_text(_string(cid))
        for name, value in self.cursor.items():
            _string(name)
            if type(value) not in (str, int):
                raise ValueError('expected a string or integer cursor value')


class Adapter(typing.Protocol):
    """Translate checked source bytes into deterministic, linked CAS blocks."""

    input_schema: str
    translation: str

    def derive(self, cas: Cas, data: bytes) -> Projection:
        """Return only after the complete part has been consumed."""
        ...


@dataclass(frozen=True)
class Manifest:
    """Describe one translation; use dataclasses.asdict for the portable JSON form."""

    schema: str
    source: Source
    input_schema: str
    translation: str
    raw_root: str
    derived: Projection

    @classmethod
    def from_dict(cls, value: dict) -> 'Manifest':
        """Decode the version-one JSON envelope; verification requires a trusted pin."""
        _object(value, cls)
        manifest = cls(**{**value, 'source': Source(**_object(value['source'], Source)),
                          'derived': Projection(**_object(value['derived'], Projection))})
        manifest._validate()
        return manifest

    def _validate(self):
        from .wikipedia import Wikipedia
        from .commoncrawl import CommonCrawl
        from .osm import Osm, OsmHistory

        if _string(self.schema) != 'covalence.history/v1':
            raise ValueError('unsupported history manifest')
        if type(self.source) is not Source or type(self.derived) is not Projection:
            raise ValueError('expected a source pin and projection')
        self.source._validate()
        self.derived._validate()
        raw = Cid.from_text(_string(self.raw_root))
        if (raw.codec.name, raw.hash.name, len(raw.digest)) != ('raw', 'blake3', 32):
            raise ValueError('expected a raw BLAKE3 root')
        _string(self.input_schema)
        translation = _string(self.translation)
        for adapter in (Wikipedia, CommonCrawl, Osm, OsmHistory):
            if translation == adapter.translation:
                adapter._validate_projection(self.input_schema, self.derived)


def load(cas: Cas, source: Source, adapter: Adapter, data: bytes) -> Manifest:
    """Check the pin, retain the same bytes, and index them before returning a manifest."""
    source.check(data)
    raw = cas.put(data)
    manifest = Manifest('covalence.history/v1', source, adapter.input_schema, adapter.translation,
                        str(raw), adapter.derive(cas, data))
    manifest._validate()
    return manifest


def verify(cas: Cas, source: Source, adapter: Adapter, manifest: Manifest) -> None:
    """Replay the checked raw block in scratch and check all durable derived links.

    The caller supplies the trusted source pin and adapter. No verification write
    goes to the store under test. The scratch store can hold the full projection.
    """
    manifest._validate()
    source._validate()
    if manifest.source != source:
        raise ValueError('manifest source differs from pin')
    raw = cas.get(Cid(manifest.raw_root))
    if raw is None:
        raise ValueError('missing raw block')
    if load(Cas.memory(), source, adapter, raw) != manifest:
        raise ValueError('manifest differs from replay')
    pending = [Cid(s) for s in manifest.derived.roots.values()]
    seen = set()
    while pending:
        cid = pending.pop()
        if cid in seen:
            continue
        data = cas.get(cid)
        if data is None:
            raise ValueError(f'missing derived block: {cid}')
        seen.add(cid)
        if cid.codec.name == 'dag-cbor':
            pending.extend(Value.decode(data).links())
