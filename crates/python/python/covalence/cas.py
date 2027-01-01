"""Clients, typed DRISL records and directory snapshots for Covalence stores."""

import asyncio
import collections.abc
import concurrent.futures
import contextvars
import functools
import itertools
import os
import sys
import typing

from . import (
    Cid,
    IntegrityError,
    SchemaError,
    StoreError,
    UnsupportedError,
    Value,
    _native,
)
from ._native import (
    BlockRead,
    BlockTransfer,
    CachedCas,
    VerifiedCas,
    WriteBatch,
    link,
    read_many,
    read_path,
    verify_blocks,
    verify_closure,
    walk_blocks,
)
from .files import ChunkedFile

__all__ = [
    "AsyncCas",
    "BlockRead",
    "BlockTransfer",
    "CachedCas",
    "CasClient",
    "DrislModel",
    "VerifiedCas",
    "WriteBatch",
    "decode_typed",
    "export_snapshot",
    "get_typed",
    "import_snapshot",
    "link",
    "put_typed",
    "read_many",
    "read_path",
    "verify_blocks",
    "verify_closure",
    "walk_blocks",
]


class CasClient(typing.Protocol):
    """The two block operations supplied by a writable covalence.Cas."""

    def put(self, data: bytes, /) -> Cid:
        """Store a block and return its raw BLAKE3 CID."""
        ...

    def get(self, cid: Cid, /) -> bytes | None:
        """Read a block by CID, returning None only on a miss."""
        ...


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
_P = typing.ParamSpec("_P")
_R = typing.TypeVar("_R")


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
    try:
        original = Value(value.model_dump(mode="python"))
        model = type(value).model_validate(original.to_native(), strict=True)
        validated = Value(model.model_dump(mode="python"))
    except (TypeError, ValueError) as exc:
        raise SchemaError("invalid DRISL record for this schema or profile") from exc
    return _native._put_record(client, original, validated, profile)


def _validate(value: Value, schema: type[_T]) -> _T:
    try:
        return schema.model_validate(value.to_native(), strict=True)
    except (TypeError, ValueError) as exc:
        raise SchemaError("invalid DRISL record for this schema") from exc


def decode_typed(
    cid: Cid,
    data: bytes,
    schema: type[_T],
    *,
    profile: typing.Literal["bdasl", "strict"] = "bdasl",
) -> _T:
    """Verify supplied DRISL bytes against a CID and schema without store access.

    Applies the same CID, profile and schema checks as get_typed. The caller
    must establish the expected CID and permission to use the bytes.
    """
    return _validate(_native._decode_record(cid, data, profile), schema)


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
    value = _native._get_record(client, cid, profile)
    return None if value is None else _validate(value, schema)


_Groups = collections.abc.Iterable[collections.abc.Sequence[Cid]]


def _chunks(groups: _Groups) -> collections.abc.Iterator[tuple[Cid | None, bool]]:
    """Mark the last block of each payload, including a slot for an empty payload."""
    for group in groups:
        if not group:
            yield None, True
        for index, cid in enumerate(group):
            yield cid.to_raw(), index + 1 == len(group)


def _payload(parts: list[bytes]) -> tuple[Cid, bytes]:
    data = b"".join(parts)
    return Cid.of(data), data


class AsyncCas:
    """Await the reads of any client without blocking the event loop.

    Calls run on threads of this object, up to max_concurrency at once. The
    rest wait in order. Reads verify every block, whatever the client.

    - The client must be safe to call from several threads. Every store and
      client in Covalence is.
    - Cancelling a call that still waits drops it. One that has started
      finishes in its thread, keeps its place until then, and its result is
      discarded. Bound a wait with asyncio.timeout.
    - One object serves any number of event loops. Its threads end after it
      is garbage collected.
    """

    def __init__(self, client: CasClient, *, max_concurrency: int = 8) -> None:
        """Wrap a client, or raise ValueError unless max_concurrency is positive."""
        self._source = client
        self._client = client if isinstance(client, VerifiedCas) else VerifiedCas(client)
        self._threads = concurrent.futures.ThreadPoolExecutor(
            max_concurrency, thread_name_prefix="covalence-cas"
        )

    async def get(self, cid: Cid, /) -> bytes | None:
        """Read a verified block, returning None only on a miss."""
        return await self.run(self._client.get, cid)

    async def get_many(
        self, cids: collections.abc.Sequence[Cid], *, max_bytes: int
    ) -> list[bytes | None]:
        """Read verified blocks in order in one call, as VerifiedCas.get_many does."""
        return await self.run(self._client.get_many, cids, max_bytes=max_bytes)

    async def read_many(
        self, cids: collections.abc.Sequence[Cid], *, max_bytes: int
    ) -> list[BlockRead]:
        """Report verified, missing and corrupt blocks as read_many does."""
        return await self.run(read_many, self._source, cids, max_bytes=max_bytes)

    @typing.overload
    def read_chunks(
        self, groups: ChunkedFile, *, window: int = 1
    ) -> collections.abc.AsyncIterator[bytes]: ...

    @typing.overload
    def read_chunks(
        self, groups: _Groups, *, prefetch: int = 16
    ) -> collections.abc.AsyncIterator[tuple[Cid, bytes]]: ...

    async def read_chunks(
        self, groups: ChunkedFile | _Groups, *, prefetch: int = 16, window: int = 1
    ) -> collections.abc.AsyncIterator[bytes | tuple[Cid, bytes]]:
        """Stream verified payloads from groups of CIDs or bytes from a ChunkedFile.

        For groups, yield (raw CID, bytes) per payload. A single block keeps
        its hash algorithm. Empty and multi-block payloads use BLAKE3.
        Each batch spans up to prefetch blocks across groups, counting an
        empty group as one slot. Bound block sizes at the source. A missing
        block raises StoreError and corrupt bytes raise IntegrityError.

        For a ChunkedFile, window controls ChunkedFile.iter_bytes. Consume the
        full stream to check length and SHA-256. Discard earlier bytes on error.
        """
        if isinstance(groups, ChunkedFile):
            chunks = groups.iter_bytes(self._client, window=window)
            while (chunk := await self.run(next, chunks, None)) is not None:
                yield chunk
            return

        if prefetch < 1:
            raise ValueError("prefetch must be positive")
        pending = _chunks(groups)
        parts: list[bytes] = []
        while batch := list(itertools.islice(pending, prefetch)):
            keys = [key for key, _ in batch if key is not None]
            results = iter(await self.read_many(keys, max_bytes=sys.maxsize))
            for key, last in batch:
                if key is None:
                    yield Cid.of(b""), b""
                    continue
                result = next(results)
                if result.status == "corrupt":
                    raise IntegrityError(f"block does not match {key}")
                data = result.data
                if data is None:
                    raise StoreError(f"missing block {key}")
                if last and not parts:
                    yield key, data
                    continue
                parts.append(data)
                if last:
                    yield await self.run(_payload, parts)
                    parts = []

    async def read_range(self, file: ChunkedFile, start: int, end: int) -> bytes:
        """Read [start, end) without blocking, as ChunkedFile.read_range does."""
        return await self.run(file.read_range, self._client, start, end)

    async def get_typed(
        self,
        cid: Cid,
        schema: type[_T],
        *,
        profile: typing.Literal["bdasl", "strict"] = "bdasl",
    ) -> _T | None:
        """Read and validate a DRISL record, as the function get_typed does."""
        return await self.run(get_typed, self._client, cid, schema, profile=profile)

    async def run(
        self, operation: collections.abc.Callable[_P, _R], /, *args: _P.args, **kwargs: _P.kwargs
    ) -> _R:
        """Await any other blocking call, such as put_typed, under the same limit.

        The operation sees the caller's context variables. It must not wait
        for another call of this object: with every thread taken, that never starts.
        """
        call = functools.partial(contextvars.copy_context().run, operation, *args, **kwargs)
        return await asyncio.get_running_loop().run_in_executor(self._threads, call)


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
