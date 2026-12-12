"""Composable synchronous clients and typed DRISL records for Covalence stores."""

import typing

from . import Cid, IntegrityError, Value

__all__ = [
    "CachedCas",
    "CasClient",
    "DrislModel",
    "VerifiedCas",
    "get_typed",
    "link",
    "put_typed",
]


class CasClient(typing.Protocol):
    """The two block operations supplied by a writable covalence.Cas."""

    def put(self, data: bytes, /) -> Cid:
        """Store a block and return its raw BLAKE3 CID."""
        ...

    def get(self, cid: Cid, /) -> bytes | None:
        """Read a block by CID, returning None only on a miss."""
        ...


def _put(client: CasClient, data: bytes, expected: Cid) -> Cid:
    if client.put(data) != expected:
        raise IntegrityError("store returned the wrong CID for the block")
    return expected


class VerifiedCas:
    """Check a client's write receipts and the bytes of every read."""

    def __init__(self, client: CasClient) -> None:
        self._client = client

    def put(self, data: bytes, /) -> Cid:
        """Store data and require its exact raw BLAKE3 CID."""
        return _put(self._client, data, Cid.of(data))

    def get(self, cid: Cid, /) -> bytes | None:
        """Verify returned bytes against the requested CID, or return None."""
        data = self._client.get(cid)
        if data is not None and Cid.of(data, cid.hash, cid.codec) != cid:
            raise IntegrityError("block does not match the requested CID")
        return data


class CachedCas:
    """Cache verified blocks for a single upstream authority.

    Only a miss falls through. Cache failures propagate, including after a
    successful upstream write. Keep the cache private to that authority.
    """

    def __init__(self, cache: CasClient, upstream: CasClient) -> None:
        self._cache = VerifiedCas(cache)
        self._upstream = VerifiedCas(upstream)

    def put(self, data: bytes, /) -> Cid:
        """Write and verify upstream before filling the cache."""
        cid = self._upstream.put(data)
        self._cache.put(data)
        return cid

    def get(self, cid: Cid, /) -> bytes | None:
        """Check the cache first and fill it only from a verified upstream hit."""
        data = self._cache.get(cid)
        if data is None:
            data = self._upstream.get(cid)
            if data is not None:
                self._cache.put(data)
        return data


def link(value: object) -> Cid:
    """Parse a canonical raw or DRISL BLAKE3 link from a CID or its text."""
    cid = Cid.from_text(value) if isinstance(value, str) else value
    if not isinstance(cid, Cid) or cid.hash.name != "blake3":
        raise ValueError("expected a raw or DRISL BLAKE3 CID")
    Value(cid)  # Enforce the native DASL codec and digest constraints.
    return cid


class DrislModel(typing.Protocol):
    """The Pydantic v2 model operations needed for a typed DRISL record."""

    def model_dump(self, *, mode: typing.Literal["python"]) -> dict[str, object]:
        """Return fields as native values, preserving bytes and CID links."""
        ...

    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool) -> typing.Self:
        """Validate native fields and return a model of this type."""
        ...


_T = typing.TypeVar("_T", bound=DrislModel)


def _validate(data: bytes, schema: type[_T]) -> _T:
    try:
        fields = Value.decode(data, profile="bdasl").to_native()
        model = schema.model_validate(fields, strict=True)
        encoded = Value(model.model_dump(mode="python")).encode()
    except (TypeError, ValueError) as exc:
        raise IntegrityError("invalid DRISL record for this schema") from exc
    if encoded != data:
        raise IntegrityError(
            "record does not round-trip canonically through the schema"
        )
    return model


def put_typed(client: CasClient, value: DrislModel) -> Cid:
    """Validate a canonical schema round trip, store the bytes and return their DRISL CID."""
    block = Value(value.model_dump(mode="python"))
    data = block.encode()
    _validate(data, type(value))
    cid = block.cid()
    _put(client, data, cid.to_raw())
    return cid


def get_typed(client: CasClient, cid: Cid, schema: type[_T]) -> _T | None:
    """Verify a DRISL BLAKE3 CID and its canonical schema round trip, or return None."""
    if (
        cid.codec.name != "dag-cbor"
        or cid.hash.name != "blake3"
        or len(cid.digest) != 32
    ):
        raise IntegrityError("expected a DRISL BLAKE3 CID")
    data = VerifiedCas(client).get(cid.to_raw())
    return None if data is None else _validate(data, schema)
