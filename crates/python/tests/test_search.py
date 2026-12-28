"""Exercise immutable search through the installed wheel on every platform."""

import pytest
from covalence import Cas, Cid, IntegrityError, StoreError
from covalence.search import Document, Engine, Policy, Position, Query, SegmentStore, Sort


def test_segment_cids() -> None:
    # The same fixture as the Rust format test, on each wheel runner.
    store = SegmentStore(Cas.memory(), cache_bytes=0)
    root = store.create(["body", "title"])
    assert store.blocks(root) == frozenset([root])
    for start in (0, 3):
        docs = [
            Document(
                bytes([n]), text={"body": ["café", "猫", "café"]},
                terms=[("s", "a")], ints=[("x.y", n - 2)], payload=bytes([n]) * 400,
            )
            for n in range(start, start + 3)
        ]
        root = store.append(root, add=docs, delete=[Query.id(b"\x01")])
        if not start:
            assert store.blocks(root) - {root} == {
                Cid("bafkr4ihj3tqfgpjzlosigirc35tjwz4bcwe3yy2cpgijqungvqia2gi7pe")
            }
    merged = store.compact(root, Policy(fanout=2))
    assert merged is not None
    assert store.blocks(merged) - {merged} == {
        Cid("bafkr4ibaezupymhkkv34mxhomaafa5phqtzteeeylv5llr5qkptred7wha")
    }
    assert store.compact(merged) is None
    assert len(store.open(merged).search(Query.all([]), order=[], limit=9)) == 5


def test_pages_and_concurrent_replacement() -> None:
    store = SegmentStore(Cas.memory())
    empty = store.create(["t"])
    assert store.open(empty).search(Query.all([]), order=[], limit=4) == []
    root = empty
    for key in (b"b", b"a"):
        doc = Document(key, text={"t": [("one", 3), ("1", 3), ("猫", 4)]},
                       terms=[("k", "bar")], ints=[("n", 1), ("n", 2)], payload=key)
        root = store.append(root, add=[doc])
    snap = store.open(root)
    q = (Query.phrase("t", ["1", "猫"]) | Query.word("t", "missing")) & ~Query.id(b"z")
    q = q & Query.term_prefix("k", "b") & Query.int("n", 1, 2, include_low=False)
    q = q & Query.boost(Query.word_prefix("t", "猫"), 2.0)
    order = [Sort.score(), Sort.desc("n"), Sort.asc("n"), Sort.asc("other")]
    first, = snap.search(q, order=order, limit=1)
    assert first.position.keys[1:] == [2, 1, None]
    cursor = Position(first.position.keys, first.position.id)
    assert cursor == first.position
    second, = snap.search(q, order=order, after=cursor, limit=3)
    assert [first.payload, second.payload] == [b"a", b"b"]
    merge = store.merge(root, Policy(fanout=2))
    assert merge is not None
    changed = store.append(root, add=[Document(b"a", payload=b"new")], delete=[Query.term("k", "bar")])
    applied = store.apply(changed, merge)
    assert applied is not None and store.apply(applied, merge) is None
    current = store.open(applied)
    assert current.search(q, order=[], limit=10) == []
    assert current.search(Query.all([]), order=[], limit=1)[0].payload == b"new"
    assert snap.search(q, order=order, limit=10) == [first, second]


def test_engine_settings() -> None:
    cas = Cas.memory()
    docs = [Document(bytes([n]), text={"t": ["a"]}, payload=b"text " * 200) for n in range(9)]
    roots = []
    for engine in (None, Engine(), Engine(writer_bytes=200_000, cached_blocks=0),
                   Engine(compression_level=19, block_bytes=0)):
        store = SegmentStore(cas, engine=engine)
        roots.append(store.append(store.create(["t"]), add=docs))
        hits = SegmentStore(cas).open(roots[-1]).search(Query.word("t", "a"), order=[], limit=9)
        assert [hit.payload for hit in hits] == [b"text " * 200] * 9
    assert roots[0] == roots[1] == roots[2] != roots[3]
    with pytest.raises(ValueError):
        Engine(compression_level=23)
    with pytest.raises(ValueError):
        Policy(fanout=1)


def test_search_errors() -> None:
    cas = Cas.memory()
    store = SegmentStore(cas)
    root = store.create(["t"])
    with pytest.raises(StoreError):
        SegmentStore(Cas.memory()).open(root)
    cas.put(b"\xa0")
    with pytest.raises(IntegrityError):
        store.open(Cid.of(b"\xa0", "blake3", "drisl"))
    with pytest.raises(ValueError):
        store.append(root, add=[Document(b"a"), Document(b"a")])
    with pytest.raises(ValueError):
        store.open(root).search(Query.word("other", "a"), order=[], limit=1)
    with pytest.raises(ValueError):
        store.open(root).search(Query.any([]), order=[], limit=1, after=Position([2], b"x"))
