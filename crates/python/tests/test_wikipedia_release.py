"""Exercise the release manifest and checked reconstruction through the SDK."""

from dataclasses import replace
from xml.sax.saxutils import escape

import pytest
from covalence import Cas, Cid, Value
from covalence.history.wikipedia_release import Release, ingest

from .history_fixture import fixture

STAMP = '2003-01-01T00:00:00Z'


def text(n):
    return f'{"a"*180}{n:03}{"z"*180}'


def archive(version, revisions):
    records = []
    for rid, parent, content in revisions:
        parent_xml = '' if parent is None else f'<parentid>{parent}</parentid>'
        if content is None:
            node = '<text deleted="deleted"/>'
        else:
            node = f'<text bytes="{len(content.encode())}">{escape(content)}</text>'
        records.append(f'<revision><id>{rid}</id>{parent_xml}<timestamp>{STAMP}</timestamp>'
                       f'{node}</revision>')
    source, data = fixture(('<mediawiki xmlns="http://www.mediawiki.org/xml/export-0.11/" '
                            'version="0.11"><page><id>7</id>' + ''.join(records)
                            + '</page></mediawiki>').encode())
    return replace(source, version=version), data


def ref(cas, release, rid):
    key = (7).to_bytes(8, 'big') + rid.to_bytes(8, 'big')
    return cas.map_get(release.history, key).to_native()[3]


def test_checkpoints_and_delta_roundtrip():
    cas = Cas.memory()
    source, data = archive('one', [(i, i-1, text(i)) for i in range(1, 36)])
    release = ingest(cas, source, data)
    # The v2 index must keep its original identity across implementations.
    assert str(release.history) == 'bafyr4ifyzr7ud2gfhz26opzolxsjc2cxxdgjkhncbapmjspljc3xfxmx5y'
    assert release.checkpoint_interval == 16
    for i in range(1, 36):
        restored = release.restore(cas, 7, i)
        assert (restored.parent, restored.state, restored.text) == (i-1, 'present', text(i).encode())
        stored = ref(cas, release, i)
        depth = (i-1) % 16
        if depth:
            assert stored[2] == depth
            assert not cas.has(Cid.of(text(i).encode()))
        else:
            assert stored == Cid.of(text(i).encode())
    assert release.page_at(cas, 7, STAMP).revision == 35
    assert release.page_at(cas, 7, '2002-12-31T23:59:59Z') is None

    full = ingest(cas, source, data, checkpoint_interval=1)
    assert ref(cas, full, 7) == Cid.of(text(7).encode())
    for interval in (0, 33, True, 1.0):
        with pytest.raises(ValueError, match='checkpoint interval'):
            ingest(cas, source, data, checkpoint_interval=interval)


def test_missing_checkpoint_and_false_digest():
    cas = Cas.memory()
    release = ingest(cas, *archive('one', [(1, None, text(1)), (2, 1, text(2))]))
    damaged = Cas.memory()
    for cid in (release.cid, release.history, ref(cas, release, 2)[0]):
        damaged.put(cas.get(cid))
    reopened = Release.open(damaged, release.cid)
    with pytest.raises(ValueError, match='missing Wikipedia release block'):
        reopened.restore(damaged, 7, 2)
    damaged.put(text(1).encode())
    assert reopened.restore(damaged, 7, 2).text == text(2).encode()

    [(_, first), (key, entry)] = [(k, v) for k, v in cas._history_rows(release.history)
                                 if len(k) == 16]
    bad = entry.to_native()
    bad[3][1] = bytes(32)
    first_key = key[:8] + (1).to_bytes(8, 'big')
    history = cas.put_map([(first_key, first), (key, Value(bad))])
    with pytest.raises(ValueError, match='differs from its digest'):
        replace(release, history=history).restore(cas, 7, 2)
    for depth in (0, 2, 16):
        bad[3][2] = depth
        history = cas.put_map([(key, Value(bad))])
        with pytest.raises(ValueError, match='reference|shorter'):
            replace(release, history=history).restore(cas, 7, 2)


class Interrupted(Exception):
    """Simulate stopping after committed text writes."""


class Writes:
    def __init__(self, cas, interrupt_after=None):
        self.cas = cas
        self.remaining = interrupt_after
        self.text = []

    def __getattr__(self, name):
        return getattr(self.cas, name)

    def _after(self, cid):
        self.text.append(cid)
        if self.remaining is not None and len(self.text) == self.remaining:
            raise Interrupted
        return cid

    def put(self, data):
        return self._after(self.cas.put(data))

    def put_value(self, value, *, profile='strict'):
        return self._after(self.cas.put_value(value, profile=profile))


def test_incremental_reuse_and_reopen_after_interruption(tmp_path):
    first = archive('one', [(1, 0, text(1)), (2, 1, text(2)), (3, 2, text(3)),
                            (4, None, text(4))])
    second = archive('two', [(1, 0, text(1)), (2, 1, text(2)), (3, 2, None),
                             (5, 2, text(5)), (6, 5, text(6)), (7, 6, '')])
    cas = Cas.sqlite(tmp_path/'complete')
    r1 = ingest(cas, *first)
    baseline = cas.stats()
    assert ingest(cas, *first) == r1
    assert cas.stats() == baseline
    writes = Writes(cas)
    r2 = ingest(writes, *second, previous=r1.cid)
    assert r2 == Release.open(cas, r2.cid)
    assert r2.previous == r1.cid
    assert ref(cas, r1, 1) == ref(cas, r2, 1)
    assert ref(cas, r1, 2) == ref(cas, r2, 2)
    assert all(ref(cas, r1, i)[0] not in writes.text for i in (2, 3))
    assert ref(cas, r1, 1) not in writes.text
    assert Value.decode(cas.get(ref(cas, r2, 5)[0])).links() == [ref(cas, r1, 2)[0]]
    assert r2.restore(cas, 7, 3).state == 'suppressed'
    assert r1.restore(cas, 7, 3).text == text(3).encode()
    with pytest.raises(KeyError):
        r2.restore(cas, 7, 4)
    assert r2.page_at(cas, 7, STAMP).text == b''

    path = tmp_path/'resumed'
    restart = Cas.sqlite(path)
    assert ingest(restart, *first).cid == r1.cid
    with pytest.raises(Interrupted):
        ingest(Writes(restart, 2), *second, previous=r1.cid)
    assert not restart.has(r2.cid)
    assert restart.stats()['blocks'] > baseline['blocks']
    del restart
    restart = Cas.sqlite(path)
    assert ingest(restart, *second, previous=r1.cid) == r2
    assert restart.stats() == cas.stats()
    for rid in (1, 2, 3, 5, 6, 7):
        assert r2.restore(restart, 7, rid) == r2.restore(cas, 7, rid)
    with pytest.raises(ValueError, match='differs from the previous release'):
        ingest(restart, *second, previous=r1.cid, checkpoint_interval=8)
    with pytest.raises(ValueError, match='missing Wikipedia release block'):
        ingest(Cas.memory(), *second, previous=r1.cid)


def test_out_of_order_parent_falls_back_without_forward_reference():
    cas = Cas.memory()
    release = ingest(cas, *archive('one', [(3, 2, text(3)), (1, None, text(1)),
                                          (2, 1, text(2))]))
    assert ref(cas, release, 3) == Cid.of(text(3).encode())
    assert release.restore(cas, 7, 3).parent == 2
    assert release.page_at(cas, 7, STAMP).revision == 3
