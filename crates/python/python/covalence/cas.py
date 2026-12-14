"""Synchronous clients, typed DRISL records and directory snapshots for Covalence stores."""

import collections.abc
import os
import typing

from . import Cid, IntegrityError, SchemaError, UnsupportedError, Value, _native

__all__ = [
    "CachedCas",
    "CasClient",
    "DrislModel",
    "VerifiedCas",
    "export_snapshot",
    "get_typed",
    "import_snapshot",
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


def _check_profile(profile: str) -> None:
    if profile not in ("bdasl", "strict"):
        raise ValueError("expected bdasl or strict")


def link(value: object, *, profile: typing.Literal["bdasl", "strict"] = "bdasl") -> Cid:
    """Accept a raw or DRISL CID or its canonical text.

    "strict" requires SHA-256. "bdasl" also allows BLAKE3. Invalid links
    or profiles raise ValueError.
    """
    _check_profile(profile)
    cid = Cid.from_text(value) if isinstance(value, str) else value
    if not isinstance(cid, Cid):
        raise ValueError("expected a CID or its text")
    Value(cid)  # Enforce the native DASL codec and digest constraints.
    if profile == "strict" and cid.hash.name != "sha256":
        raise ValueError("strict links require SHA-256")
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


def put_typed(
    client: CasClient,
    value: DrislModel,
    *,
    profile: typing.Literal["bdasl", "strict"] = "bdasl",
) -> Cid:
    """Check a schema round trip, store the record and return its DRISL BLAKE3 CID.

    "strict" requires SHA-256 links inside the record. "bdasl" also allows
    BLAKE3 links. Both profiles require a raw BLAKE3 write receipt.
    Invalid records raise SchemaError before the write. An incorrect receipt
    raises IntegrityError.
    """
    _check_profile(profile)
    try:
        data = Value(value.model_dump(mode="python")).encode()
        fields = Value.decode(data, profile=profile).to_native()
        model = type(value).model_validate(fields, strict=True)
        encoded = Value(model.model_dump(mode="python")).encode()
    except (TypeError, ValueError) as exc:
        raise SchemaError("invalid DRISL record for this schema or profile") from exc
    if encoded != data:
        raise SchemaError("record does not round-trip canonically through the schema")
    cid = Cid.of(data, codec="drisl")
    _put(client, data, cid.to_raw())
    return cid


def get_typed(
    client: CasClient,
    cid: Cid,
    schema: type[_T],
    *,
    profile: typing.Literal["bdasl", "strict"] = "bdasl",
) -> _T | None:
    """Verify a DRISL block and validate it with the current schema, or return None.

    The client must be able to read the corresponding raw BLAKE3 or SHA-256
    CID. The profile governs links inside the block. "strict" requires
    SHA-256 links and "bdasl" also allows BLAKE3.

    Invalid CIDs or wire data raise IntegrityError. The schema can apply
    defaults and decides how to handle extra fields. Validation failures
    raise SchemaError.
    """
    _check_profile(profile)
    if not isinstance(cid, Cid) or cid.codec.name != "dag-cbor":
        raise IntegrityError("expected a DRISL CID")
    try:
        link(cid)
    except ValueError as exc:
        raise IntegrityError("expected a DRISL BLAKE3 or SHA-256 CID") from exc
    data = VerifiedCas(client).get(cid.to_raw())
    if data is None:
        return None
    try:
        fields = Value.decode(data, profile=profile).to_native()
    except ValueError as exc:
        raise IntegrityError("invalid DRISL block for this profile") from exc
    try:
        return schema.model_validate(fields, strict=True)
    except (TypeError, ValueError) as exc:
        raise SchemaError("invalid DRISL record for this schema") from exc


def import_snapshot(
    client: CasClient,
    directory: str | os.PathLike[str],
    *,
    exclude: collections.abc.Iterable[str] = (),
    max_files: int = 10_000,
    max_entries: int = 20_000,
    max_file_bytes: int = 32 << 20,
    max_bytes: int = 256 << 20,
) -> Cid:
    """Store a stable Unix directory and return its DRISL BLAKE3 root CID.

    The scan stores raw files and covalence.fs.dir.v1 directories, including
    empty ones. It rejects symlinks, hard links and special files. Keep the
    source unchanged throughout the scan.

    - Exclusions are exact paths relative to the root, separated by slashes.
      Excluding a directory skips its whole subtree.
    - max_files counts included files. max_entries also counts directories
      below the root. The byte limits apply per file and across all files.
      Relative paths may have at most 64 components.
    - Every distinct block is read back after the last write. Wrong receipts
      and missing or corrupt blocks on readback raise IntegrityError.
      Exceeding a limit raises ValueError. Failure can leave stored blocks.
    """
    if os.name != "posix":
        raise UnsupportedError("snapshot import requires Unix")
    if isinstance(exclude, (str, bytes)):
        raise TypeError("exclude must be a collection of relative paths")
    return _native._import_snapshot(
        client,
        directory,
        tuple(exclude),
        (max_files, max_entries, max_file_bytes, max_bytes),
    )


def export_snapshot(
    client: CasClient,
    root: Cid,
    directory: str | os.PathLike[str],
    *,
    max_files: int = 10_000,
    max_entries: int = 20_000,
    max_file_bytes: int = 32 << 20,
    max_bytes: int = 256 << 20,
) -> None:
    """Verify a covalence.fs.dir.v1 snapshot and export it to a new Unix directory.

    Checks the whole tree in memory before creating any output. All links
    must use BLAKE3 and files must be raw blocks. Keep the existing parent
    and the new directory under exclusive control until this returns.

    - Each path gets its own regular file (0644) or directory (0755).
      Limits apply as in import_snapshot, counting repeated content per path.
    - Missing blocks raise StoreError. Invalid CIDs, corrupt blocks and
      malformed directories raise IntegrityError.
    - A local I/O failure raises OSError and can leave partial output.
    """
    if os.name != "posix":
        raise UnsupportedError("snapshot export requires Unix")
    if not isinstance(root, Cid):
        raise IntegrityError("expected a DRISL BLAKE3 directory CID")
    _native._export_snapshot(
        client, root, directory, (max_files, max_entries, max_file_bytes, max_bytes)
    )
