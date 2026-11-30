"""Store and read release-scoped Wikipedia histories with bounded text deltas."""

import typing
from dataclasses import dataclass, fields

from covalence import Cas, Cid, Value
from covalence._native import _history_delta, _history_patch
from . import Source, _count
from .wikipedia import Revision, _Index, _key, _project, _timestamp

__all__ = ['Release', 'ingest']

_SCHEMA = 'covalence.wikipedia.release/v2'
_MAX_INTERVAL = 32
_STATES = ('absent', 'suppressed')
_TextRef = Cid | list | str


def _link(value, codec):
    return (isinstance(value, Cid) and value.codec.name == codec
            and value.hash.name == 'blake3' and len(value.digest) == 32)


def _interval(value):
    if type(value) is not int or not 1 <= value <= _MAX_INTERVAL:
        raise ValueError(f'checkpoint interval must be an integer in 1..{_MAX_INTERVAL}')


def _block(cas, cid):
    data = cas.get(cid)
    if data is None:
        raise ValueError(f'missing Wikipedia release block: {cid}')
    return data


def _ref_info(ref, interval):
    if ref in _STATES:
        return ref, None, 0
    if _link(ref, 'raw'):
        return 'present', ref.digest, 0
    if (type(ref) is list and len(ref) == 3 and _link(ref[0], 'dag-cbor')
            and type(ref[1]) is bytes and len(ref[1]) == 32
            and type(ref[2]) is int and 0 < ref[2] < interval):
        return 'present', ref[1], ref[2]
    raise ValueError('invalid Wikipedia revision text reference')


def _read_text(cas, ref, interval):
    state, digest, depth = _ref_info(ref, interval)
    if state != 'present':
        return state, None
    if depth == 0:
        return state, _block(cas, ref)
    cid = ref[0]
    patches = []
    for _ in range(depth):
        if not _link(cid, 'dag-cbor'):
            raise ValueError('Wikipedia delta chain is shorter than its declared depth')
        patch = Value.decode(_block(cas, cid)).to_native()
        if (type(patch) is not list or len(patch) != 4
                or type(patch[1]) is not int or patch[1] < 0
                or type(patch[2]) is not int or patch[2] < 0 or type(patch[3]) is not bytes):
            raise ValueError('invalid Wikipedia delta block')
        cid, prefix, suffix, middle = patch
        patches.append((prefix, suffix, middle))
    if not _link(cid, 'raw'):
        raise ValueError('Wikipedia delta chain has no full checkpoint at its declared depth')
    data = _block(cas, cid)
    for prefix, suffix, middle in reversed(patches):
        data = _history_patch(data, prefix, suffix, middle)
    if Cid.of(data).digest != digest:
        raise ValueError('reconstructed Wikipedia text differs from its digest')
    return state, data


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
        if not _link(cid, 'dag-cbor'):
            raise ValueError('expected a DRISL BLAKE3 release CID')
        value: typing.Any = Value.decode(_block(cas, cid)).to_native()
        if type(value) is not list or len(value) != 7 or value[0] != _SCHEMA:
            raise ValueError('expected a v2 Wikipedia release manifest')
        _, pin, previous, history, interval, pages, revisions = value
        if type(pin) is not dict or pin.keys() != {f.name for f in fields(Source)}:
            raise ValueError('expected a Wikipedia source pin')
        source = Source(**pin)
        source._validate()
        if previous is not None and not _link(previous, 'dag-cbor'):
            raise ValueError('invalid previous Wikipedia release link')
        if not _link(history, 'dag-cbor'):
            raise ValueError('invalid Wikipedia history link')
        _interval(interval)
        _count(pages)
        _count(revisions)
        return cls(cid, source, previous, history, interval, pages, revisions)

    def restore(self, cas: Cas, page: int, revision: int) -> Revision:
        """Read a revision from this release, raising KeyError if it is absent."""
        parent, stamp, offset, ref = self._entry(cas, _key(page) + _key(revision))
        state, data = _read_text(cas, ref, self.checkpoint_interval)
        return Revision(page, revision, parent, stamp, offset, state, data)

    def page_at(self, cas: Cas, page: int, utc: str) -> Revision | None:
        """Read this release's latest revision at or before UTC, breaking ties by ID."""
        _timestamp(utc)
        _, timeline = self._entry(cas, _key(page))
        for stamp, revision in reversed(timeline):
            if stamp <= utc:
                return self.restore(cas, page, revision)
        return None

    def _entry(self, cas, key):
        value = cas.map_get(self.history, key)
        if value is None:
            raise KeyError(key.hex())
        return value.to_native()


class _ReleaseIndex(_Index):
    def __init__(self, cas, interval, prior) -> None:
        super().__init__(cas)
        self.interval = interval
        self.prior = prior
        self.active_page = None
        self.current: dict[int, _TextRef] = {}
        self.last: tuple[int, bytes | str] | None = None

    def store_text(self, rid, parent, stamp, text):
        if self.page != self.active_page:
            self.active_page = self.page
            self.current.clear()
            self.last = None
        assert self.page is not None
        old = self.prior.get(_key(self.page) + _key(rid))
        digest = Cid.of(text).digest if isinstance(text, bytes) else None
        state = 'present' if digest is not None else text
        ref = self._store(rid, parent, stamp, text, state, digest, old)
        self.current[rid] = ref
        self.last = rid, text
        return ref

    def _store(self, rid, parent, stamp, text, state, digest, old):
        if old is not None and old[:2] == [parent, stamp]:
            old_state, old_digest, _ = _ref_info(old[3], self.interval)
            if (old_state, old_digest) == (state, digest):
                return old[3]
        if not isinstance(text, bytes):
            return text
        if self.interval > 1:
            base_ref, base_text = self._base(rid, parent)
            if base_ref is not None:
                _, base_digest, base_depth = _ref_info(base_ref, self.interval)
                if digest == base_digest:
                    return base_ref
                if base_depth + 1 < self.interval:
                    if base_text is None:
                        _, base_text = _read_text(self.cas, base_ref, self.interval)
                    prefix, suffix, middle = _history_delta(base_text, text)
                    link = base_ref if base_depth == 0 else base_ref[0]
                    patch = [link, prefix, suffix, middle]
                    if len(Value(patch).encode()) < len(text):
                        return [self.cas.put_value(patch, profile='bdasl'), digest, base_depth + 1]
        return self.cas.put(text)

    def _base(self, rid, parent):
        ref = self.current.get(parent)
        if ref is None and parent is not None and parent != rid:
            old_parent = self.prior.get(_key(self.page) + _key(parent))
            if old_parent is not None:
                ref = old_parent[3]
        if ref is not None and ref not in _STATES:
            text = self.last[1] if self.last is not None and self.last[0] == parent else None
            return ref, text
        if self.last is not None and isinstance(self.last[1], bytes):
            return self.current[self.last[0]], self.last[1]
        return None, None


def ingest(
    cas: Cas, source: Source, data: bytes, *, previous: Cid | None = None,
    checkpoint_interval: int | None = None,
) -> Release:
    """Check and index a complete export, returning its v2 release manifest.

    Pass the prior release CID to reuse identical revisions from the same store.
    The interval defaults to 16 for the first release and is inherited thereafter.
    An interval of one stores full text only. Replaying a pinned input after an
    interruption reuses durable blocks and yields the same manifest.
    """
    source.check(data)
    prior = Release.open(cas, previous) if previous is not None else None
    if checkpoint_interval is None:
        checkpoint_interval = prior.checkpoint_interval if prior else 16
    _interval(checkpoint_interval)
    if prior is not None and checkpoint_interval != prior.checkpoint_interval:
        raise ValueError('checkpoint interval differs from the previous release')
    old = {} if prior is None else {
        key: value.to_native()
        for key, value in cas._history_rows(prior.history) if len(key) == 16
    }
    index = _ReleaseIndex(cas, checkpoint_interval, old)
    root = _project(index, data)
    pin = {f.name: getattr(source, f.name) for f in fields(Source)}
    cid = cas.put_value([_SCHEMA, pin, previous, root, checkpoint_interval,
                         index.pages, index.revisions], profile='bdasl')
    return Release(cid, source, previous, root, checkpoint_interval, index.pages, index.revisions)
