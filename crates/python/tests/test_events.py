"""Pinned event roots, incremental pages and replay using only CAS blocks."""

import base64
from collections.abc import Callable, Iterator
from pathlib import Path

import pytest
from covalence import Cas, Cid, IntegrityError, Kv, ProllyMap, StoreError, UnsupportedError, Value
from covalence.cache import MemoryLruCache
from covalence.cas import CachedCas, VerifiedCas, WriteBatch, walk_blocks
from covalence.events import EventIndex, MissingEventError, event_key, subject_key


def project(position: int, cid: Cid, value: Value) -> tuple[str, Cid]:
    fields = value.to_native()
    assert isinstance(fields, dict)
    item = fields["item"]
    assert isinstance(item, str)
    return item, cid


def test_key_encoding() -> None:
    assert event_key(256) == b"e/\0\0\0\0\0\0\x01\0"
    assert event_key(255) < event_key(256) < event_key(2**64 - 1)
    assert subject_key("") == b"s/"
    assert subject_key("a/é") == b"s/a/\xc3\xa9" != subject_key("a/e\u0301")
    for invalid in (-1, True, 2**64):
        with pytest.raises(ValueError):
            event_key(invalid)


def test_pages_match_existing_layout_and_keep_pinned_reads() -> None:
    cas = Cas.memory()
    a, b, c = [cas.put_value({"item": k, "n": i}) for i, k in enumerate(["x", "x", "x/é"], 1)]
    empty = EventIndex(cas, metadata={"log": "demo"})
    assert empty.position == 0
    assert empty.replay(project) == []
    assert empty.append([], project) == empty.root
    empty.check_anchor(None)

    before = EventIndex(cas, empty.append([(1, a)], project))
    before.check_anchor((1, a))
    for anchor in (None, (True, a), (2, a), (1, b), (1, a.to_raw())):
        with pytest.raises(IntegrityError, match="anchor"):
            before.check_anchor(anchor)
    after = EventIndex(cas, before.append([(2, b), (3, c)], project))
    assert after.position == 3
    assert after.metadata == Value({"log": "demo"})
    assert list(before.range()) == [(1, a)]
    assert list(after.range(2, 3)) == [(2, b)]
    assert list(after.range(3, 2)) == []
    assert list(after.prefix("x")) == [("x", b), ("x/é", c)]
    assert list(after.prefix("x/é")) == [("x/é", c)]
    assert list(after.diff(before.root)) == [
        (b"", Value({"log": "demo", "position": 1}), Value({"log": "demo", "position": 3})),
        (event_key(2), None, Value(b)),
        (event_key(3), None, Value(c)),
        (subject_key("x"), Value(a), Value(b)),
        (subject_key("x/é"), None, Value(c)),
    ]
    assert empty.append(enumerate([a, b, c], 1), project) == after.root
    # Built with Cas.put_map on dev18, independently of the key helpers.
    assert str(after.root) == "bafyr4ib37qcfnrsee555rx5kvz57lgl6tncfdpfsfuhlkxj6miwmr2w36q"
    assert after.replay(project) == [a, b, c]
    assert list(after.diff(after.root)) == []


def test_cached_index_flushes_only_new_blocks_before_publication() -> None:
    class Origin:
        store = Cas.memory()
        reads = 0
        writes = 0

        def get(self, cid: Cid) -> bytes | None:
            self.reads += 1
            return self.store.get(cid)

        def put(self, data: bytes) -> Cid:
            raise AssertionError("expected a batch")

        def put_many(self, data: list[bytes]) -> list[Cid]:
            self.writes += 1
            return self.store.put_many(data)

    origin = Origin()
    cached = CachedCas(MemoryLruCache[Cid, bytes](1 << 20), origin)
    root = None
    expected = []
    for n in range(1, 21):
        batch = WriteBatch(cached, max_bytes=1 << 20)
        store = batch.store
        cid = store.put_value({"item": str(n % 3), "n": n})
        expected.append(cid)
        root = EventIndex(store, root).append([(n, cid)], project)
        ProllyMap(store, root).verify()
        assert origin.store.get(root) is None
        assert batch.flush() >= 2
        assert origin.writes == n
    assert origin.reads == 0
    assert EventIndex(origin.store, root).replay(project) == expected


def test_cursor_preserves_and_compares_all_metadata_as_dasl() -> None:
    cas = Cas.memory()
    with pytest.raises(ValueError, match="reserved"):
        EventIndex(cas, metadata={"position": 0})
    meta = {"tag": [True]}
    index = EventIndex(cas, metadata=meta)
    meta["tag"].clear()
    assert index.metadata == Value({"tag": [True]})
    assert EventIndex(cas, index.root, metadata={"tag": [True]}).root == index.root
    for wrong in ({}, {"tag": [1]}):
        with pytest.raises(IntegrityError, match="metadata"):
            EventIndex(cas, index.root, metadata=wrong)
        with pytest.raises(IntegrityError, match="metadata"):
            index.diff(EventIndex(cas, metadata=wrong).root)
    for invalid in [
        Value(None), Value([]), Value({}),
        Value({"position": -1}), Value({"position": False}), Value({"position": "0"}),
    ]:
        with pytest.raises(IntegrityError, match="cursor"):
            EventIndex(cas, cas.put_map([(b"", invalid)]))
    with pytest.raises(IntegrityError, match="cursor"):
        EventIndex(cas, cas.put_map([]))


def test_append_checks_whole_page_before_applying_edits() -> None:
    cas = Cas.memory()
    a, b = [cas.put_value({"item": k}) for k in ("a", "b")]
    index = EventIndex(cas)
    for rows in ([(0, a)], [(True, a)], [(2, a)], [(1, a), (3, b)], [(1, a), (2, a)]):
        with pytest.raises(IntegrityError):
            index.append(rows, project)
    cas.put(b"\xff")
    for bad in (a.to_raw(), Value(1).cid("sha256"), Cid.of(b"\xff", codec="drisl")):
        with pytest.raises(IntegrityError):
            index.append([(1, a), (2, bad)], project)
    with pytest.raises(MissingEventError, match="missing event at position 2"):
        index.append([(1, a), (2, Value("missing").cid())], project)

    def compare(position: int, cid: Cid, value: Value) -> tuple[str, Cid]:
        if value != Value({"item": "a"}):
            raise LookupError("record disagrees with journal")
        return project(position, cid, value)

    with pytest.raises(LookupError, match="journal"):
        index.append([(1, a), (2, b)], compare)
    assert index.position == 0
    assert index.replay(project) == []


_Row = tuple[int, Cid, bytes]


def reader(cas: Cas) -> Callable[[int, Cid, Value], tuple[str, _Row]]:
    checked = VerifiedCas(cas)

    def read(position: int, cid: Cid, value: Value) -> tuple[str, _Row]:
        fields = value.to_native()
        assert isinstance(fields, dict)
        tag, payload = fields["tag"], fields["payload"]
        assert isinstance(tag, str) and isinstance(payload, Cid)
        block = checked.get(payload)
        if block is None:
            raise StoreError("missing payload")
        return tag, (position, cid, block)

    return read


def test_cold_replay_and_rebuild_with_different_pages(tmp_path: Path) -> None:
    source = Cas.memory()
    latest = {}
    expected = []
    for i in range(1, 257):
        tag, data = f"s:{i % 7}", bytes([i % 8])
        record = {"tag": tag, "payload": source.put(data), "nonce": i}
        cid = source.put_value(record, profile="bdasl")
        latest[tag] = cid
        expected.append((i, cid, data))
    index = EventIndex(source, metadata={"name": "one"})
    root = index.append(((i, cid) for i, cid, _ in expected), reader(source))
    path = tmp_path / "cold.db"
    fresh = Cas.sqlite_simple(path)
    for cid, data in walk_blocks(source, [root], max_blocks=512, max_bytes=1 << 20):
        assert fresh.put(data) == cid.to_raw()
    del index, source, fresh

    cold = Cas.sqlite_simple(path, read_only=True)
    pinned = EventIndex(cold, Cid(bytes(root)), metadata={"name": "one"})
    rows = pinned.replay(reader(cold))
    assert rows == expected
    assert list(pinned.prefix()) == sorted(latest.items())
    assert list(pinned.range(255)) == [(i, cid) for i, cid, _ in rows[-2:]]
    with pytest.raises(UnsupportedError):
        pinned.append([(257, rows[0][1])], reader(cold))

    writable = Cas.sqlite_simple(path)
    rebuilt = EventIndex(writable, metadata={"name": "one"})
    for start in range(0, len(rows), 17):
        page = [(i, cid) for i, cid, _ in rows[start : start + 17]]
        rebuilt = EventIndex(writable, rebuilt.append(page, reader(writable)))
    assert rebuilt.root == root


def test_replay_rejects_valid_maps_with_inconsistent_entries() -> None:
    cas = Cas.memory()
    a, b = [cas.put_value({"item": "x", "n": i}) for i in (1, 2)]
    root = EventIndex(cas).append([(1, a), (2, b)], project)
    for edit in [
        (b"", Value({"position": 1})),
        (b"", Value({"position": 3})),
        (event_key(1), None),
        (event_key(1), Value(b)),
        (event_key(2), Value(b.to_raw())),
        (event_key(2), Value("not a link")),
        (event_key(1) + b"\0", Value(a)),
        (b"extra", Value(b)),
        (subject_key("x"), None),
        (subject_key("x"), Value(a)),
        (subject_key("unknown"), Value(b)),
        (b"s/\xff", Value(b)),
    ]:
        forged = ProllyMap(cas, root)
        forged.apply([edit])
        forged.verify()
        with pytest.raises(IntegrityError):
            EventIndex(cas, forged.root).replay(project)


@pytest.mark.parametrize("target", ["map", "event", "payload"])
def test_replay_requires_intact_map_and_linked_blocks(target: str) -> None:
    kv = Kv.memory()
    cas = Cas.kv(kv)
    payload = cas.put(b"payload")
    event = cas.put_value({"tag": "s", "payload": payload}, profile="bdasl")
    root = EventIndex(cas).append([(1, event)], reader(cas))
    index = EventIndex(cas, root)
    assert index.replay(reader(cas)) == [(1, event, b"payload")]
    cid = {"map": root, "event": event, "payload": payload}[target]
    incomplete = Cas.memory()
    for link, block in walk_blocks(cas, [root], max_blocks=3, max_bytes=4096):
        if link != cid:
            incomplete.put(block)
    with pytest.raises(StoreError) as missing:
        EventIndex(incomplete, root).replay(reader(incomplete))
    assert isinstance(missing.value, MissingEventError) == (target == "event")

    key = b"blake3/" + base64.b32encode(cid.digest).lower().rstrip(b"=") + b"/bytes"
    kv.put(key, b"corrupt")
    with pytest.raises(IntegrityError):
        index.replay(reader(cas))


def test_native_calls_preserve_iterator_and_projection_exceptions() -> None:
    cas = Cas.memory()
    empty = EventIndex(cas)
    cid = cas.put_value({"item": "x"})
    failure = LookupError("journal unavailable")

    def interrupted() -> Iterator[tuple[int, Cid]]:
        yield 1, cid
        raise failure

    def reject(position: int, link: Cid, value: Value) -> tuple[str, Cid]:
        raise failure

    with pytest.raises(LookupError) as caught:
        empty.append(interrupted(), project)
    assert caught.value is failure
    head = EventIndex(cas, empty.append([(1, cid)], project))
    with pytest.raises(LookupError) as caught:
        head.replay(reject)
    assert caught.value is failure
    assert head.replay(project) == [cid]
