"""Composition and schema boundaries of the synchronous CAS clients."""

from collections.abc import Callable
from dataclasses import dataclass
from typing import Annotated, Literal, Self

import pytest
from covalence import Cas, Cid, DeniedError, IntegrityError, Value
from covalence.cas import CachedCas, VerifiedCas, get_typed, link, put_typed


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


@dataclass(frozen=True)
class Record:
    """A strict schema that drops unknown fields."""

    parent: Cid

    def model_dump(self, *, mode: Literal["python"]) -> dict[str, object]:
        assert mode == "python"
        return {"parent": self.parent}

    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool) -> Self:
        assert strict
        if not isinstance(obj, dict) or "parent" not in obj:
            raise ValueError("missing parent")
        return cls(link(obj["parent"]))


def test_typed_native_interop(local_cas_factory: Callable[[], Cas]) -> None:
    store = local_cas_factory()
    record = Record(store.put(b"parent"))
    block = Value({"parent": record.parent})
    assert get_typed(store, block.cid(), Record) is None
    cid = put_typed(VerifiedCas(store), record)
    assert cid == block.cid() == store.put_value(block, profile="bdasl")
    assert get_typed(store, cid, Record) == record
    assert link(str(cid)) == cid
    with pytest.raises(IntegrityError):
        get_typed(store, cid.to_raw(), Record)


def test_typed_rejects_bad_cids_and_lossy_schemas() -> None:
    parent = Cid.of(b"parent")
    record = Record(parent)
    cid = Value({"parent": parent}).cid()
    store = Store([], "bad", receipt=cid)
    with pytest.raises(IntegrityError):
        put_typed(store, record)  # Same digest, wrong receipt codec.
    store.data = Value({"parent": cid}).encode()
    with pytest.raises(IntegrityError):
        get_typed(store, cid, Record)
    for data in (
        b"invalid",
        Value({}).encode(),
        Value({"parent": parent, "extra": 1}).encode(),
        Value({"parent": str(parent)}).encode(),
    ):
        store.data = data
        with pytest.raises(IntegrityError):
            get_typed(store, Cid.of(data, codec="drisl"), Record)
    for invalid in (
        str(parent).upper(),
        Cid.of(b"x", "sha256"),
        Cid.of(b"x", codec="git-raw"),
        Cid.from_parts("raw", "blake3", b"short"),
    ):
        with pytest.raises(ValueError):
            link(invalid)


def test_validate_before_writing() -> None:
    store = Store([], "upstream")
    with pytest.raises(IntegrityError, match="invalid DRISL"):
        put_typed(store, Record(Cid.of(b"x", "sha256")))
    assert not store.calls


def test_pydantic_v2() -> None:
    pytest.importorskip("pydantic", minversion="2")
    from pydantic import BaseModel, BeforeValidator, ConfigDict

    class Message(BaseModel):
        model_config = ConfigDict(arbitrary_types_allowed=True)
        parent: Annotated[Cid, BeforeValidator(link)]
        body: bytes

    store = Cas.memory()
    message = Message.model_validate(
        {"parent": str(store.put(b"parent")), "body": b"\xff"}
    )
    cid = put_typed(store, message)
    assert get_typed(store, cid, Message) == message
