"""Records written through the Python API, and what callers can rely on."""

import csv
from collections.abc import Callable
from pathlib import Path

import pytest
from covalence import (
    Cas,
    Cid,
    IntegrityError,
    Kv,
    ProllyMap,
    StoreError,
    UnsupportedError,
)
from covalence.refs import MemoryRefs, NativeRefs, SqliteRefs
from covalence.repo import (
    LtHash,
    Repo,
    RepoConflictError,
    RepoOp,
    Snapshot,
    Write,
    check_format,
    next_tid,
    record_element,
)

NOTE = "com.example.note"
SPACE = "at:space/did:plc:org/com.example.group/default"


def note(text: str) -> dict[str, str]:
    return {"$type": NOTE, "text": text}


def repo(cas: Cas, refs: NativeRefs | None = None) -> Repo:
    return Repo(cas, refs or MemoryRefs(), "amy", space=SPACE, repo="did:plc:amy")


def test_conflicts_say_what_the_write_found() -> None:
    records = repo(Cas.memory())
    assert records.head() is None
    first, ops = records.apply([Write.create(NOTE, "1", note("one"))])
    one = first.get(NOTE, "1")
    assert one is not None
    assert [(op.collection, op.rkey, op.cid, op.prev) for op in ops] == [(NOTE, "1", one, None)]

    with pytest.raises(RepoConflictError) as conflict:
        records.apply([Write.create(NOTE, "1", note("two"))])
    lost = conflict.value
    assert (lost.collection, lost.rkey, lost.current) == (NOTE, "1", one)

    second, _ = records.apply([Write.put(NOTE, "1", note("two"), swap=one)])
    for stale in (Write.put(NOTE, "1", note("three"), swap=one), Write.delete(NOTE, "1", swap=one)):
        with pytest.raises(RepoConflictError):
            records.apply([stale])
    with pytest.raises(RepoConflictError) as conflict:
        records.apply([Write.put(NOTE, "2", note("two"))], swap_commit=first.cid)
    lost = conflict.value
    assert (lost.collection, lost.rkey, lost.current) == (None, None, second.cid)

    # The same records again make no commit.
    same, ops = records.apply([Write.put(NOTE, "1", note("two")), Write.delete(NOTE, "2")])
    assert (same.cid, ops) == (second.cid, [])


def test_a_reader_follows_operations_and_the_map(tmp_path: Path) -> None:
    path = tmp_path / "records.db"
    cas = Cas.sqlite(path)
    records = repo(cas, SqliteRefs(path))
    first, _ = records.apply([Write.create(NOTE, str(n), note(str(n))) for n in range(3)])
    last, _ = records.apply([Write.delete(NOTE, "0"), Write.put(NOTE, "1", note("new"))])
    last.verify()
    assert last.rev > first.rev

    state = LtHash(first.state.state)
    ops = last.ops_since(first)
    assert state.apply(ops) == LtHash.from_records(last.list(), expected_digest=last.state.digest)
    for op in ops:
        state = op.apply_to(state)
    assert state == last.state
    assert state.digest == last.state.digest

    # Any process can open the state by its Cid, or read the map directly.
    copy = Snapshot.open(Cas.sqlite(path), last.cid)
    assert (copy.space, copy.repo, copy.rev) == (SPACE, "did:plc:amy", last.rev)
    listed = copy.list(NOTE)
    assert [(collection, rkey) for collection, rkey, _ in listed] == [(NOTE, "1"), (NOTE, "2")]
    entries = ProllyMap(cas, copy.records).range()
    assert [(key.decode(), value.to_native()) for key, value in entries] == [
        (f"{collection}/{rkey}", cid) for collection, rkey, cid in listed
    ]


@pytest.mark.parametrize(
    "write",
    [
        lambda: Write.create(NOTE, "..", note("bad key")),
        lambda: Write.create("note", "1", note("bad collection")),
        lambda: Write.create("com.example.other", "1", note("another $type")),
        lambda: Write.create(NOTE, "1", note("x" * (1 << 20))),
    ],
)
def test_invalid_records_raise_value_error(write: Callable[[], Write]) -> None:
    records = repo(Cas.memory())
    with pytest.raises(ValueError):
        records.apply([write()])
    assert records.head() is None


def test_another_repositorys_name_is_refused() -> None:
    cas, refs = Cas.memory(), MemoryRefs()
    repo(cas, refs).apply([Write.create(NOTE, "1", note("one"))])
    other = Repo(cas, refs, "amy", space=SPACE, repo="did:plc:bob")
    with pytest.raises(IntegrityError):
        other.head()


@pytest.mark.parametrize("store", ["memory", "sqlite", "kv"])
def test_a_deleted_record_can_be_erased(store: str, tmp_path: Path) -> None:
    path = tmp_path / "records.db"
    match store:
        case "memory":
            cas = Cas.memory()
        case "sqlite":
            cas = Cas.sqlite(path)
        case _:
            cas = Cas.kv(Kv.memory(), "cas")
    records = repo(cas)
    first, _ = records.apply([Write.create(NOTE, "1", note("a private sentence"))])
    last, ops = records.apply([Write.delete(NOTE, "1")])
    cid = ops[0].prev
    assert cid is not None
    assert not any(other == cid for _, _, other in last.list())
    for _ in range(2):
        cas.erase([cid])
        assert not cas.has(cid)
    if store == "sqlite":
        for file in tmp_path.iterdir():
            assert b"a private sentence" not in file.read_bytes()
    # An erased record is missing, which differs from a deleted one.
    assert last.read(NOTE, "1") is None
    with pytest.raises(StoreError):
        first.read(NOTE, "1")


def test_erase_needs_a_blake3_cid_and_a_store_that_can() -> None:
    cas = Cas.memory()
    with pytest.raises(ValueError):
        cas.erase([Cid.of(b"block", "sha2-256")])
    with pytest.raises(UnsupportedError):
        Cas.fossil().erase([cas.put(b"block")])


def test_formats_are_those_of_lexicon() -> None:
    tid = next_tid()
    record = f"{SPACE}/did:web:example.com/{NOTE}/1"
    for format, good, bad in (
        ("at-uri", f"at://did:plc:amy/{NOTE}/1", "https://example.com"),
        ("at-uri", record, f"{SPACE}/did:web:example.com"),
        ("datetime", "2026-12-24T12:00:00.000Z", "2026-12-24"),
        ("did", "did:web:example.com", "did:web"),
        ("nsid", NOTE, "note"),
        ("record-key", tid, "."),
        ("space-ref", SPACE, record),
        ("tid", tid, tid.upper()),
    ):
        assert check_format(format, good) == good  # type: ignore[arg-type]
        with pytest.raises(ValueError):
            check_format(format, bad)  # type: ignore[arg-type]
    with pytest.raises(ValueError, match="unknown string format"):
        check_format("uuid", tid)  # type: ignore[arg-type]


def test_record_digest_vectors() -> None:
    # Fixed CIDs and independent BLAKE3 XOF / little-endian lane / SHA-256 vectors.
    one = Cid("bafyr4igth62ivnnn74tjvylswkngse77at3pezrapj5i5f3pf3gvohkesi")
    two = Cid("bafyr4ig4o4h76u7vba27rtevpya4bvltdu6c5vkeyn2usoriycn6lyexmm")
    element = record_element(NOTE, "a:1", one)
    assert (
        element
        == "com.example.note/a:1/bafyr4igth62ivnnn74tjvylswkngse77at3pezrapj5i5f3pf3gvohkesi"
    )
    create = RepoOp(NOTE, "a:1", cid=one)
    add = RepoOp(NOTE, "b", cid=one)
    replace = RepoOp(NOTE, "a:1", cid=two, prev=one)
    delete = RepoOp(NOTE, "b", prev=one)
    first = create.apply_to(LtHash())
    assert first == LtHash().add(element)
    assert first.state[:16].hex() == "5c52b1fdac0433b73de372d5a46cf105"
    assert first.digest.hex() == "5d2aad37af5c407a3542e537342fcf58dd1e6a3285713dfd7ad925a8e7337bc1"
    both = add.apply_to(first)
    assert both.digest.hex() == "e3f4760dc3915d7efe8c2628eeabd9a493c1aeca0436d4329fd4c7903699f569"
    updated = LtHash(both.state).apply([replace])
    assert (
        updated.digest.hex() == "c605cb231c3ce7eebeb2be9d06ce706574b590849d5c34649b535f485bc7a756"
    )
    records = [(NOTE, "a:1", two), (NOTE, "b", one)]
    assert LtHash.from_records(reversed(records), expected_digest=updated.digest) == updated
    final = first.apply([add, replace, delete])
    assert final == delete.apply_to(updated) == LtHash.from_records(records[:1])
    assert final.digest.hex() == "99339b278332f516d05dbf5fbd3498518eec54c22d4a072889cbaa2d98f0e4cf"
    assert first == LtHash.from_records([(NOTE, "a:1", one)])
    assert (
        LtHash.from_records([]).digest.hex()
        == "e5a00aa9991ac8a5ee3109844d84a55583bd20572ad3ffcd42792f3c36b183ad"
    )


def test_external_snapshot_validation() -> None:
    cid = Cid.of(b"a", "sha256", "drisl")
    assert record_element(NOTE, "a", cid) == f"{NOTE}/a/{cid}"
    with pytest.raises(ValueError):
        RepoOp(NOTE, "a")
    with pytest.raises(ValueError):
        record_element(NOTE, "a/b", cid)
    with pytest.raises(ValueError):
        RepoOp("invalid", "a", prev=cid)
    with pytest.raises(ValueError):
        LtHash.from_records([(NOTE, "a", cid), (NOTE, "a", Cid.of(b"b"))])
    for wrong in [b"", LtHash().digest, LtHash().state]:
        with pytest.raises(IntegrityError):
            LtHash.from_records([(NOTE, "a", cid)], expected_digest=wrong)


def test_hiloop_record_digests() -> None:
    # Captured at 571c5a750095 with Python 3.14 and covalence 0.1.0.dev25.
    vectors = Path(__file__).resolve().parents[2] / "cas/repo/tests/vectors/record-digests.tsv"
    records: list[tuple[str, str, Cid]] = []
    state = LtHash()
    with vectors.open(newline="") as stream:
        for row in csv.DictReader(stream, delimiter="\t"):
            collection, rkey = row["collection"], row["rkey"]
            cid = Cid.from_bytes(bytes.fromhex(row["cid_bytes_hex"]))
            element = record_element(collection, rkey, cid)
            assert element.encode("utf-8") == bytes.fromhex(row["element_hex"])
            records.append((collection, rkey, cid))
            state = RepoOp(collection, rkey, cid=cid).apply_to(state)
            expected = bytes.fromhex(row["digest_hex"])
            assert state.digest == expected
            assert LtHash.from_records(records, expected_digest=expected) == state
    assert len(records) == 3
    while records:
        collection, rkey, cid = records.pop()
        state = state.apply([RepoOp(collection, rkey, prev=cid)])
        assert state == LtHash.from_records([*records, (collection, rkey, None)])
    assert state == LtHash()
    with pytest.raises(ValueError):
        LtHash.from_records([(collection, rkey, None), (collection, rkey, cid)])
