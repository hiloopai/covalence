"""Chunk boundaries, typed manifests and checked streaming across CAS clients."""

from collections.abc import Callable
from hashlib import sha256
from io import BytesIO

import pytest
from covalence import Cas, Cid, IntegrityError, SchemaError, StoreError, Value
from covalence.cache import MemoryLruCache
from covalence.cas import CachedCas, decode_typed, get_typed, put_typed, walk_blocks
from covalence.files import ChunkedFile


@pytest.mark.parametrize("data", [b"", b"abc", b"abcabcX"])
def test_short_reads_preserve_layout_and_repeated_links(
    local_cas_factory: Callable[[], Cas], data: bytes
) -> None:
    store = local_cas_factory()
    source = BytesIO(b"!" + data)
    source.seek(1)
    requests: list[int] = []

    class ShortReads:
        def read(self, size: int) -> bytearray:
            requests.append(size)
            return bytearray(source.read(min(size, 2)))

    file = ChunkedFile.store(
        store, ShortReads(), size=len(data), sha256=sha256(data).digest(), block_size=3
    )
    assert file == ChunkedFile.store(
        store, BytesIO(data), size=len(data), sha256=sha256(data).digest(), block_size=3, window=2
    )
    chunks = [data[i : i + 3] for i in range(0, len(data), 3)]
    assert file.blocks == tuple(map(Cid.of, chunks))
    assert 1 <= min(requests) <= max(requests) <= 3
    assert requests[-1] == 1 and not source.closed
    assert list(file.iter_bytes(store)) == chunks
    cid = put_typed(store, file)
    wire = Value(
        {
            "type": "covalence.chunked-file.v1",
            "size": len(data),
            "sha256": sha256(data).digest(),
            "blocks": list(file.blocks),
        }
    )
    assert cid == wire.cid()
    assert file.block_size is None
    fixed = file.with_block_size(3)
    assert fixed.block_size == 3
    root = put_typed(store, fixed)
    assert get_typed(store, root, ChunkedFile) == fixed
    assert fixed.read_range(store, 0, len(data)) == data
    if data == b"abcabcX":
        # Rust and JavaScript pin the same records.
        assert str(root) == "bafyr4ifjhfafuddoqnqhunmjb2juahb4uv43saj55xkafcomaqvmsq5pji"
        assert str(cid) == "bafyr4iepwenchv6xkcanwrfiadid2bwp3r7tip5dvoon6h4tf74fkjsooq"
    assert get_typed(store, cid, ChunkedFile) == file
    assert decode_typed(wire.cid("sha256"), wire.encode(), ChunkedFile) == file
    graph = dict(walk_blocks(store, [cid], max_blocks=3, max_bytes=1024))
    assert set(graph) == {cid, *file.blocks}


def test_verified_manifest_and_block_reads_share_one_cache() -> None:
    store = Cas.memory()
    file = ChunkedFile.store(
        store, BytesIO(b"aa"), size=2, sha256=sha256(b"aa").digest(), block_size=1
    )
    cid = put_typed(store, file)
    reads: list[Cid] = []

    class Origin:
        def get(self, key: Cid) -> bytes | None:
            reads.append(key)
            return store.get(key)

        def put(self, data: bytes) -> Cid:
            raise AssertionError("unexpected upstream write")

    cache = MemoryLruCache[Cid, bytes](1024)
    client = CachedCas(cache, Origin())
    for _ in range(2):
        loaded = get_typed(client, cid, ChunkedFile)
        assert loaded is not None
        assert b"".join(loaded.iter_bytes(client)) == b"aa"
    assert reads == [cid.to_raw(), file.blocks[0]]
    cache.set(file.blocks[0], b"b")
    with pytest.raises(IntegrityError):
        next(file.iter_bytes(client))
    cache.set(cid.to_raw(), b"other")
    with pytest.raises(IntegrityError):
        get_typed(client, cid, ChunkedFile)
    assert len(reads) == 2


def test_bad_metadata_is_rejected_before_io() -> None:
    stream = BytesIO(b"x")
    digest = sha256(b"x").digest()
    for size, checksum, block_size in [
        (True, digest, 1),
        (-1, digest, 1),
        (1, digest[:-1], 1),
        (1, digest, 0),
        (1, digest, ChunkedFile.MAX_BLOCK_SIZE + 1),
        (ChunkedFile.MAX_BLOCKS + 1, digest, 1),
    ]:
        with pytest.raises(ValueError):
            ChunkedFile.store(
                Cas.memory(), stream, size=size, sha256=checksum, block_size=block_size
            )
        assert stream.tell() == 0


@pytest.mark.parametrize("source", [b"x", b"xy!", b"xx"])
def test_declared_bytes_must_match(source: bytes) -> None:
    store = Cas.memory()
    with pytest.raises(IntegrityError):
        ChunkedFile.store(
            store, BytesIO(source), size=2, sha256=sha256(b"xy").digest(), block_size=1
        )
    assert store.get(Cid.of(b"x")) == b"x"


def test_source_contract_and_block_receipts() -> None:
    class Overread:
        def read(self, size: int) -> bytes:
            return bytes(size + 1)

    digest = sha256(b"x").digest()
    with pytest.raises(ValueError, match="more bytes"):
        ChunkedFile.store(Cas.memory(), Overread(), size=1, sha256=digest)

    class BadReceipt:
        def put(self, data: bytes) -> Cid:
            return Cid.of(data, codec="drisl")

        def get(self, cid: Cid) -> bytes | None:
            raise AssertionError("unexpected read")

    with pytest.raises(IntegrityError):
        ChunkedFile.store(BadReceipt(), BytesIO(b"x"), size=1, sha256=digest)


def test_callback_errors_propagate_unchanged() -> None:
    error = OSError("stream unavailable")

    class Unavailable:
        def read(self, size: int) -> bytes:
            raise error

        def get(self, cid: Cid) -> bytes | None:
            raise error

        def put(self, data: bytes) -> Cid:
            raise error

    failed = Unavailable()
    digest = sha256(b"x").digest()
    with pytest.raises(OSError) as source_error:
        ChunkedFile.store(Cas.memory(), failed, size=1, sha256=digest)
    assert source_error.value is error
    with pytest.raises(OSError) as write_error:
        ChunkedFile.store(failed, BytesIO(b"x"), size=1, sha256=digest)
    assert write_error.value is error
    stream = ChunkedFile(1, digest, (Cid.of(b"x"),)).iter_bytes(failed)
    with pytest.raises(OSError) as read_error:
        next(stream)
    assert read_error.value is error
    assert list(stream) == []


def test_external_manifests_require_native_links_and_exact_fields() -> None:
    file = ChunkedFile(1, sha256(b"x").digest(), (Cid.of(b"x"),))
    fields = file.model_dump(mode="python")
    changes: list[dict[str, object]] = [
        {"type": "unknown"},
        {"block_size": 1},
        {"type": ChunkedFile.FIXED_TAG},
        {"type": ChunkedFile.FIXED_TAG, "block_size": True},
        {"type": ChunkedFile.FIXED_TAG, "block_size": 0},
        {"type": ChunkedFile.FIXED_TAG, "block_size": -1},
        {"type": ChunkedFile.FIXED_TAG, "block_size": 1, "extra": None},
        {"extra": None},
        {"blocks": [str(file.blocks[0])]},
        {"blocks": [Cid.of(b"x", codec="drisl")]},
        {"blocks": [Cid.of(b"x", "sha256")]},
        {"blocks": []},
        {"size": True},
        {"size": ChunkedFile.MAX_BLOCK_SIZE + 1},
        {"sha256": file.sha256.hex()},
    ]
    for invalid in changes:
        value = Value(fields | invalid)
        with pytest.raises(SchemaError):
            decode_typed(value.cid(), value.encode(), ChunkedFile)
    value = Value(fields)
    with pytest.raises(IntegrityError):
        decode_typed(value.cid().to_raw(), value.encode(), ChunkedFile)
    with pytest.raises(IntegrityError):
        decode_typed(value.cid(), b"", ChunkedFile)
    with pytest.raises(IntegrityError):
        decode_typed(value.cid(), value.encode(), ChunkedFile, profile="strict")


def test_stream_checks_length_digest_and_missing_blocks_lazily() -> None:
    store = Cas.memory()
    a, b = store.put(b"a"), Cid.of(b"b")
    file = ChunkedFile(2, sha256(b"ab").digest(), (a, b))
    stream = file.iter_bytes(store)
    assert next(stream) == b"a"
    with pytest.raises(StoreError):
        next(stream)
    store.put(b"b")
    for invalid in [
        ChunkedFile(3, file.sha256, (a, b)),
        ChunkedFile(2, file.sha256, (b, a)),
        ChunkedFile(2, file.sha256, (a, store.put(b""))),
        ChunkedFile(2, file.sha256, (a, store.put(b"bc"))),
    ]:
        stream = invalid.iter_bytes(store)
        next(stream)
        with pytest.raises(IntegrityError):
            next(stream)
    with pytest.raises(IntegrityError):
        list(ChunkedFile(0, file.sha256, ()).iter_bytes(store))


def test_oversized_block_is_never_yielded() -> None:
    data = bytes(ChunkedFile.MAX_BLOCK_SIZE + 1)
    store = Cas.memory()
    file = ChunkedFile(
        len(data) + 1, sha256(data + b"x").digest(), (store.put(data), store.put(b"x"))
    )
    with pytest.raises(IntegrityError):
        next(file.iter_bytes(store))


def test_ranges_check_the_layout_and_the_block_even_for_one_byte() -> None:
    cas = Cas.memory()
    links = tuple(map(cas.put, [b"ab", b"cde", b"fg"]))
    legacy = ChunkedFile(7, sha256(b"abcdefg").digest(), links)
    fixed = legacy.with_block_size(3)
    assert legacy.read_range(cas, 1, 6) == b"bcdef"
    for start in (0, 6):
        with pytest.raises(IntegrityError):
            fixed.read_range(cas, start, start + 1)
    with pytest.raises(IntegrityError):
        next(fixed.iter_bytes(cas))
    with pytest.raises(StoreError):
        fixed.read_range(Cas.memory(), 3, 4)
    cache = MemoryLruCache[Cid, bytes](1024)
    cache.set(links[1], b"cd!")
    with pytest.raises(IntegrityError):
        fixed.read_range(CachedCas(cache, cas), 3, 4)
    for start, end in [(-1, 0), (True, 2), (4, 3), (1, 8), (8, 8)]:
        with pytest.raises(ValueError):
            fixed.read_range(cas, start, end)
