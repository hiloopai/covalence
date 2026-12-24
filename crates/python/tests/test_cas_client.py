"""Composition and schema boundaries of the synchronous CAS clients."""

import sqlite3
from collections.abc import Callable
from dataclasses import dataclass
from hashlib import sha256
from pathlib import Path
from typing import Annotated, Literal, Self

import pytest
from covalence import Cas, Cid, DeniedError, IntegrityError, SchemaError, Value
from covalence.cache import MemoryLruCache
from covalence.cas import CachedCas, VerifiedCas, get_typed, link, put_typed, walk_blocks
from covalence.files import ChunkedFile


@dataclass
class Store:
    """Record call order and simulate client failures at either layer."""

    calls: list[str]
    name: str
    data: bytes | None = None
    receipt: Cid | None = None
    denied: bool = False

    def put(self, data: bytes) -> Cid:
        self.calls.append(f"{self.name}.put")
        if self.denied:
            raise DeniedError()
        self.data = data
        return self.receipt or Cid.of(data)

    def get(self, cid: Cid) -> bytes | None:
        self.calls.append(f"{self.name}.get")
        if self.denied:
            raise DeniedError()
        return self.data


def test_durable_first() -> None:
    calls: list[str] = []
    cache, upstream = Store(calls, "cache"), Store(calls, "upstream")
    client = CachedCas(cache, upstream)
    upstream.denied = True
    with pytest.raises(DeniedError):
        client.put(b"x")
    assert calls == ["upstream.put"]
    upstream.denied = False
    upstream.receipt = Cid.of(b"x", codec="drisl")
    with pytest.raises(IntegrityError):
        client.put(b"x")
    assert cache.data is None
    upstream.receipt = None
    cache.denied = True
    with pytest.raises(DeniedError):
        client.put(b"y")
    assert upstream.data == b"y"
    cache.denied = False
    calls.clear()
    assert client.put(b"") == Cid.of(b"")
    assert calls == ["upstream.put", "cache.put"]
    upstream.denied = True
    assert client.get(Cid.of(b"")) == b""
    assert calls[-1] == "cache.get"


def test_read_through() -> None:
    calls: list[str] = []
    cache, upstream = Store(calls, "cache"), Store(calls, "upstream")
    client = CachedCas(cache, upstream)
    cid = Cid.of(b"x")
    assert client.get(cid) is None
    assert calls == ["cache.get", "upstream.get"]
    upstream.data = b"corrupt"
    with pytest.raises(IntegrityError):
        client.get(cid)
    assert cache.data is None
    upstream.data = b"x"
    cache.receipt = Cid.of(b"other")
    with pytest.raises(IntegrityError):
        client.get(cid)
    cache.receipt = cache.data = None
    calls.clear()
    assert client.get(cid) == b"x"
    assert calls == ["cache.get", "upstream.get", "cache.put"]
    calls.clear()
    cache.data = b"corrupt"
    with pytest.raises(IntegrityError):
        client.get(cid)
    cache.denied = True
    with pytest.raises(DeniedError):
        client.get(cid)
    assert calls == ["cache.get", "cache.get"]


def test_wrapping_a_native_subclass_preserves_python_overrides() -> None:
    refusal = DeniedError("outside this client's scope")

    class Restricted(VerifiedCas):
        def get(self, cid: Cid, /) -> bytes | None:
            raise refusal

    upstream = Cas.memory()
    cid = upstream.put(b"hidden")
    client = CachedCas(Cas.memory(), Restricted(upstream))
    with pytest.raises(DeniedError) as raised:
        client.get(cid)
    assert raised.value is refusal
    for wrapped in (Restricted(upstream), client):
        with pytest.raises(DeniedError) as raised:
            wrapped.get_many([cid], max_bytes=6)
        assert raised.value is refusal


class Origin:
    """Count dispatches into a real native provider."""

    def __init__(self) -> None:
        self.store = Cas.memory()
        self.batches: list[tuple[list[Cid], int]] = []
        self.points: list[Cid] = []

    def put(self, data: bytes) -> Cid:
        return self.store.put(data)

    def get(self, key: Cid) -> bytes | None:
        self.points.append(key)
        return self.store.get(key)

    def get_many(self, keys: list[Cid], *, max_bytes: int) -> list[bytes | None]:
        self.batches.append((keys, max_bytes))
        return self.store.get_many(keys, max_bytes=max_bytes)


def test_wrappers_preserve_one_native_batch() -> None:
    origin = Origin()
    values = [bytes([i]) for i in range(32)]
    keys = [origin.put(value) for value in values]
    verified = VerifiedCas(origin)
    cached = CachedCas(MemoryLruCache[Cid, bytes](128), verified)
    for client in (verified, cached):
        origin.batches.clear()
        assert client.get_many(keys, max_bytes=32) == values
        assert origin.batches == [(keys, 32)]
        assert not origin.points
    origin.batches.clear()
    assert cached.get_many(keys, max_bytes=32) == values
    assert not origin.batches and not origin.points


def test_partial_hits_duplicates_and_overflow() -> None:
    origin = Origin()
    cache = MemoryLruCache[Cid, bytes](128)
    client = CachedCas(cache, origin)
    a, b = client.put(b"a"), origin.put(b"bb")
    absent = Cid.of(b"missing")
    keys = [b, a, absent, b]
    with pytest.raises(OverflowError):
        client.get_many(keys, max_bytes=4)
    assert b not in cache
    assert client.get_many(keys, max_bytes=5) == [b"bb", b"a", None, b"bb"]
    assert origin.batches == [([b, absent], 3), ([b, absent], 4)]
    with pytest.raises(OverflowError):
        client.get_many([b, b], max_bytes=3)
    cache.set(b, b"bad")
    with pytest.raises(IntegrityError):
        client.get_many([b], max_bytes=3)
    assert not origin.points


@pytest.mark.parametrize("response", [[b"a"], [b"b", b"a"], [b"a", bytearray(b"b")]])
def test_bad_upstream_batch_does_not_fill_cache(response: object) -> None:
    class Broken(Store):
        def get_many(self, keys: list[Cid], *, max_bytes: int) -> object:
            return response

    cache = MemoryLruCache[Cid, bytes](128)
    client = CachedCas(cache, Broken([], "origin"))
    with pytest.raises(IntegrityError):
        client.get_many([Cid.of(b"a"), Cid.of(b"b")], max_bytes=2)
    assert not cache


def test_windowed_walk_and_file_preserve_order_and_limits() -> None:
    origin = Origin()
    keys = [origin.put(bytes([i])) for i in range(4)]
    root = origin.store.put_value([*keys, keys[0]], profile="bdasl")
    client = VerifiedCas(origin)
    expected = list(walk_blocks(origin.store, [root], max_blocks=5, max_bytes=1024))
    total = sum(len(data) for _, data in expected)
    assert list(walk_blocks(client, [root], max_blocks=5, max_bytes=total, window=4)) == expected
    assert [len(batch) for batch, _ in origin.batches] == [1, 4]
    with pytest.raises(ValueError):
        list(walk_blocks(origin.store, [root], max_blocks=5, max_bytes=total - 1, window=4))
    with pytest.raises(OverflowError):  # Preserve the Python provider’s exception.
        list(walk_blocks(client, [root], max_blocks=5, max_bytes=total - 1, window=4))
    with pytest.raises(ValueError):
        list(walk_blocks(client, [root], max_blocks=4, max_bytes=total, window=4))
    origin.batches.clear()
    data = bytes(range(4))
    file = ChunkedFile(len(data), sha256(data).digest(), tuple(keys))
    assert b"".join(file.iter_bytes(client, window=2)) == data
    assert [batch for batch, _ in origin.batches] == [keys[:2], keys[2:]]
    broken = ChunkedFile(len(data), sha256(b"x").digest(), tuple(keys))
    with pytest.raises(IntegrityError):
        list(broken.iter_bytes(client, window=2))
    assert not origin.points
    assert b"".join(file.iter_bytes(client, window=10)) == data
    assert origin.points == [keys[-1]]
    with pytest.raises(ValueError):
        file.iter_bytes(client, window=0)


@dataclass(frozen=True)
class Record:
    """A schema that supplies a default and drops unknown fields."""

    parent: Cid
    note: str | None = None

    def model_dump(self, *, mode: Literal["python"]) -> dict[str, object]:
        assert mode == "python"
        return {"parent": self.parent, "note": self.note}

    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool) -> Self:
        assert strict
        if not isinstance(obj, dict) or "parent" not in obj:
            raise ValueError("missing parent")
        note = obj.get("note")
        if note is not None and not isinstance(note, str):
            raise TypeError("expected text for note")
        return cls(link(obj["parent"]), note)


def test_typed_native_interop(local_cas_factory: Callable[[], Cas]) -> None:
    store = local_cas_factory()
    record = Record(store.put(b"parent"))
    block = Value({"parent": record.parent, "note": None})
    assert get_typed(store, block.cid(), Record) is None
    cid = put_typed(VerifiedCas(store), record)
    assert cid == block.cid() == store.put_value(block, profile="bdasl")
    assert get_typed(store, cid, Record) == record
    assert link(str(cid)) == cid
    with pytest.raises(IntegrityError):
        get_typed(store, cid.to_raw(), Record)


def test_typed_rejects_wrong_receipts_and_corrupt_reads() -> None:
    parent = Cid.of(b"parent")
    record = Record(parent)
    cid = Value(record.model_dump(mode="python")).cid()
    store = Store([], "bad", receipt=cid)
    with pytest.raises(IntegrityError):
        put_typed(store, record)  # Same digest, wrong receipt codec.
    store.data = Value({"parent": cid}).encode()
    with pytest.raises(IntegrityError, match="does not match"):
        get_typed(store, cid, Record)


def test_typed_rejects_invalid_roots_before_reading() -> None:
    store = Store([], "upstream")
    for cid in (
        Cid.of(b"x", "sha256", "raw"),
        Cid.of(b"x", "sha3_256", "drisl"),
        Cid.from_parts("drisl", "sha256", b"short"),
        Cid.from_parts("drisl", "blake3", b"short"),
    ):
        with pytest.raises(IntegrityError):
            get_typed(store, cid, Record)
    assert not store.calls


@pytest.mark.parametrize("data", (b"invalid", b"\xb8\x00", b"\xa0\x00", b"\xf9\x00\x00"))
def test_invalid_wire_with_matching_digest_is_an_integrity_error(data: bytes) -> None:
    # Truncated data, a non-minimal map head, trailing bytes and a float.
    store = Store([], "upstream", data=data)
    with pytest.raises(IntegrityError) as raised:
        get_typed(store, Cid.of(data, codec="drisl"), Record)
    assert isinstance(raised.value.__cause__, ValueError)


def test_reads_follow_the_current_schema() -> None:
    store = Cas.memory()
    parent = Cid.of(b"parent")
    old = store.put_value({"parent": parent}, profile="bdasl")
    assert get_typed(store, old, Record) == Record(parent, note=None)
    other = store.put_value({"parent": str(parent), "extra": 1})
    assert get_typed(store, other, Record) == Record(parent)
    for fields, cause in (({}, ValueError), ({"parent": parent, "note": 3}, TypeError)):
        cid = store.put_value(fields, profile="bdasl")
        with pytest.raises(SchemaError) as raised:
            get_typed(store, cid, Record)
        assert isinstance(raised.value.__cause__, cause)
        assert not isinstance(raised.value, IntegrityError)


def test_validate_before_writing() -> None:
    store = Store([], "upstream")
    parent = Cid.of(b"x")
    with pytest.raises(SchemaError, match="round-trip"):
        put_typed(store, Record(str(parent)))  # Validation would turn text into a link.
    for note in (3, 1.5):  # Wrong schema type and unencodable DRISL, respectively.
        with pytest.raises(SchemaError) as raised:
            put_typed(store, Record(parent, note))
        assert isinstance(raised.value.__cause__, (TypeError, ValueError))
    assert not store.calls


@pytest.mark.parametrize("codec", ("raw", "drisl"))
def test_link_profiles(codec: str) -> None:
    sha = Cid.of(b"x", "sha256", codec)
    blake = Cid.of(b"x", "blake3", codec)
    assert link(sha) == link(str(sha), profile="strict") == sha
    assert link(str(blake)) == link(blake, profile="bdasl") == blake
    with pytest.raises(ValueError):
        link(blake, profile="strict")
    for invalid in (
        str(sha).upper(),
        bytes(sha),
        Cid.of(b"x", "sha256", "git-raw"),
        Cid.of(b"x", "sha3_256", codec),
        Cid.from_parts(codec, "blake3", b"short"),
        Cid.from_parts(codec, "sha256", b"short"),
    ):
        with pytest.raises(ValueError):
            link(invalid)


def test_unknown_profile_fails_before_io() -> None:
    store = Store([], "upstream")
    cid = Value({}).cid()
    with pytest.raises(ValueError):
        link(cid, profile="lenient")
    with pytest.raises(ValueError):
        put_typed(store, Record(cid), profile="lenient")
    with pytest.raises(ValueError):
        get_typed(store, cid, Record, profile="lenient")
    assert not store.calls


def test_typed_profiles_govern_links_without_changing_write_keys() -> None:
    store = Cas.memory()
    record = Record(Cid.of(b"x", "sha256"))
    block = Value(record.model_dump(mode="python"))
    cid = put_typed(store, record, profile="strict")
    assert cid == block.cid() == put_typed(store, record)
    assert get_typed(store, cid, Record, profile="strict") == record
    assert get_typed(store, block.cid("sha256"), Record) is None

    upstream = Store([], "upstream")
    with pytest.raises(SchemaError):
        put_typed(upstream, Record(cid), profile="strict")
    assert not upstream.calls
    nested = store.put_value({"parent": record.parent, "extra": [cid]}, profile="bdasl")
    assert get_typed(store, nested, Record) == record
    with pytest.raises(IntegrityError):
        get_typed(store, nested, Record, profile="strict")


def test_typed_reads_verify_the_requested_sha256_key() -> None:
    record = Record(Cid.of(b"x", "sha256"))
    block = Value(record.model_dump(mode="python"))
    cid = block.cid("sha256")

    class Indexed(Store):
        def get(self, key: Cid) -> bytes | None:
            assert key == cid.to_raw()
            return self.data

    store = Indexed([], "upstream", data=block.encode())
    assert get_typed(store, cid, Record) == record
    assert get_typed(store, cid, Record, profile="strict") == record
    store.data = Value({}).encode()
    with pytest.raises(IntegrityError, match="does not match"):
        get_typed(store, cid, Record, profile="strict")


def test_pydantic_v2() -> None:
    pytest.importorskip("pydantic", minversion="2")
    from pydantic import BaseModel, BeforeValidator, ConfigDict, ValidationError

    class Message(BaseModel):
        model_config = ConfigDict(arbitrary_types_allowed=True, extra="forbid")
        parent: Annotated[Cid, BeforeValidator(link)]
        body: bytes

    class MessageV2(Message):
        note: str | None = None

    store = Cas.memory()
    message = Message.model_validate(
        {"parent": str(store.put(b"parent")), "body": b"\xff"}
    )
    cid = put_typed(store, message)
    assert get_typed(store, cid, Message) == message
    evolved = get_typed(store, cid, MessageV2)
    assert evolved == MessageV2(parent=message.parent, body=b"\xff", note=None)
    assert "note" not in evolved.model_fields_set
    assert put_typed(store, evolved) != cid

    for fields in (
        {"parent": message.parent},
        {"parent": message.parent, "body": "coercible text"},
        {"parent": message.parent, "body": b"x", "extra": True},
    ):
        invalid = store.put_value(fields, profile="bdasl")
        with pytest.raises(SchemaError) as raised:
            get_typed(store, invalid, MessageV2)
        assert isinstance(raised.value.__cause__, ValidationError)


def test_cold_file_ranges_do_not_fetch_neighboring_blocks() -> None:
    origin = Origin()
    size = 64 << 10
    blocks = [bytes([i]) * size for i in range(32)]
    keys = list(map(origin.put, blocks))
    data = b"".join(blocks)
    legacy = ChunkedFile(len(data), sha256(data).digest(), tuple(keys))
    file = legacy.with_block_size(size)
    start = 16 * size
    assert file.read_range(origin, start, start) == b""
    assert file.read_range(origin, start, start + size) == blocks[16]
    assert file.read_range(origin, start + 1, start + size + 1) == data[start + 1 : start + size + 1]
    assert origin.points == [keys[16]]
    assert origin.batches == [(keys[16:18], 2 * size)]
    origin.points.clear()
    assert legacy.read_range(origin, size, size + 1) == b"\x01"
    assert origin.points == keys[:2]


def test_warm_hits_reuse_the_verified_python_buffer_until_replaced() -> None:
    upstream = Cas.memory()
    data = bytes(range(256)) * 4096
    key = upstream.put(data)
    alias = Cid.of(data, codec="drisl")
    cache = MemoryLruCache[Cid, bytes](len(data))
    client = CachedCas(cache, upstream)
    cold = client.get(alias)
    assert cold == data
    assert client.get(key) is cold
    assert client.get(alias) is cold
    assert all(x is cold for x in client.get_many([key, alias], max_bytes=2 * len(data)))
    stats = cache.stats()
    assert (stats.hits, stats.misses, stats.weight) == (4, 1, len(data))
    assert cache[key] is cold

    # Replacing a verified entry through the public mapping drops its proof.
    cache[key] = data[:-1] + b"!"
    with pytest.raises(IntegrityError):
        client.get(alias)
    with pytest.raises(IntegrityError):
        client.get_many([key], max_bytes=len(data))
    cache.clear()
    assert client.get(key) == data


def test_warm_fact_does_not_admit_records_under_another_profile() -> None:
    client = CachedCas(MemoryLruCache[Cid, bytes](1024), Cas.memory())
    record = Record(Cid.of(b"parent"))
    key = put_typed(client, record, profile="bdasl")
    assert get_typed(client, key, Record) == record
    with pytest.raises(IntegrityError):
        get_typed(client, key, Record, profile="strict")


def test_persistent_cache_checks_bytes_again_after_a_good_hit(tmp_path: Path) -> None:
    path = tmp_path / "cache.db"
    client = CachedCas(Cas.sqlite(str(path)), Cas.memory())
    key = client.put(b"one")
    assert client.get(key) == b"one"
    with sqlite3.connect(path) as db:
        db.execute("UPDATE blobs SET data = ?", (b"two",))
    db.close()
    with pytest.raises(IntegrityError):
        client.get(key)
