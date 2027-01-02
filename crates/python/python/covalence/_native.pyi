import builtins
import enum
from collections.abc import Callable, Iterable, Iterator, Mapping, Sequence, Set
from datetime import datetime
from os import PathLike
from pathlib import Path
from types import GenericAlias
from typing import (
    BinaryIO,
    ClassVar,
    Literal,
    Protocol,
    Self,
    TypeAlias,
    TypeVar,
    final,
    overload,
)

from _typeshed import SupportsWrite as _SupportsWrite
from typing_extensions import disjoint_base

from . import Fact
from . import config as config
from . import history as _history
from .cache import Cache as _Cache
from .cas import CasClient as _CasClient
from .history import osm as _osm
from .history import wikipedia as _wiki
from .history import wikipedia_release as _release

__all__ = [
    "ArchiveCodec",
    "Batch",
    "Blob",
    "BlobFact",
    "BlockRead",
    "BlockTransfer",
    "Budget",
    "Build",
    "BuildFailedError",
    "BuildKit",
    "BuilderUnavailableError",
    "CacheStats",
    "CachedCas",
    "Cas",
    "CheckRequest",
    "CheckResult",
    "CheckRun",
    "ChunkManifest",
    "ChunkedFile",
    "Cid",
    "Codec",
    "CompiledModule",
    "ConflictError",
    "DeniedError",
    "DigestAccumulator",
    "DigestResult",
    "Docker",
    "Document",
    "Environment",
    "Error",
    "Event",
    "EventIndex",
    "Gateway",
    "Gpu",
    "Harness",
    "Hash",
    "Head",
    "Hit",
    "IntegrityError",
    "Item",
    "Kv",
    "LeanExport",
    "LeanGraphDatabase",
    "LeanGraphView",
    "Lifecycle",
    "Limits",
    "LtHash",
    "MemoryLruCache",
    "MemoryRefs",
    "Merge",
    "MissingEventError",
    "Mount",
    "NativeProvider",
    "NativeRefs",
    "NoopCache",
    "OciChecker",
    "Policy",
    "Position",
    "ProllyMap",
    "ProviderCapabilities",
    "Query",
    "RefConflictError",
    "Repo",
    "RepoConflictError",
    "RepoOp",
    "ResolvedTask",
    "S3Refs",
    "SandboxRefusedError",
    "SandboxRoot",
    "SandboxSpec",
    "SandboxUnavailableError",
    "SchemaError",
    "SearchEngine",
    "SearchPolicy",
    "SearchSnapshot",
    "SegmentStore",
    "Snapshot",
    "Sort",
    "SqliteConnection",
    "SqliteCursor",
    "SqliteDatabase",
    "SqliteError",
    "SqliteRefs",
    "Startup",
    "Status",
    "StoreError",
    "TaskHistory",
    "TaskRoot",
    "TaskSpec",
    "Tree",
    "TreeSnapshot",
    "UnavailableError",
    "UnsupportedError",
    "UnsupportedOptionsError",
    "UnsupportedRecipeError",
    "Value",
    "Verdict",
    "VerifiedCas",
    "Vfs",
    "View",
    "Write",
    "WriteBatch",
    "WasmError",
    "WasmRuntime",
    "__version__",
    "check_format",
    "config",
    "digest_fileobj",
    "encode_key",
    "event_key",
    "get_export",
    "instrument_telemetry",
    "lean_graph_extract",
    "lean_olean_facts",
    "link",
    "next_tid",
    "olean_facts",
    "pin_image",
    "put_export",
    "read_many",
    "read_path",
    "record_element",
    "sandbox_name",
    "store_recipe",
    "subject_key",
    "uninstrument_telemetry",
    "verify_blocks",
    "verify_closure",
    "walk_blocks",
]

__version__: str

def _history_check(pin: _history.Source, data: bytes) -> None:
    """Check a pinned source length and digest."""
def _history_validate(record: _history.Manifest) -> None:
    """Check a v1 history manifest and its completed-part cursor."""
def _history_load(cas: Cas, pin: _history.Source, adapter: _history.Adapter, data: bytes) -> _history.Manifest:
    """Retain a pinned part and derive its indexes."""
def _history_verify(cas: Cas, pin: _history.Source, adapter: _history.Adapter, record: _history.Manifest) -> None:
    """Replay the pinned part in scratch and check the derived graph in the supplied store."""

_crawl_ids: tuple[str, str]
def _crawl_derive(cas: Cas, data: bytes, cdx: bytes, line: int, filename: str, offset: int) -> _history.Projection:
    """Index one gzip WARC member after checking the compressed CDXJ range."""
def _crawl_lookup(cas: Cas, manifests: Iterable[_history.Manifest], url: str, utc: str) -> tuple[str, str, bytes, str, bytes | None] | None:
    """Read the latest exact URL at or before the given UTC timestamp."""

_osm_translation: str
_osm_archive_ids: tuple[str, str]

def _osm_pbf(data: bytes) -> None:
    """Check the complete framing of an OSM PBF part."""
def _osm_schema(baseline: bool) -> str:
    """Name the wire format for this regional part."""
def _osm_derive(cas: Cas, data: bytes, feed: str, sequence: int, utc: str, baseline: bool) -> _history.Projection:
    """Index one pinned regional cut."""
def _osm_derive_archive(cas: Cas, data: bytes, through: str) -> _history.Projection:
    """Index one complete OSM history part."""
def _osm_history(cas: Cas, manifests: Iterable[_history.Manifest], kind: str, oid: int | str, utc: str) -> list[_osm.Version]:
    """Read available versions through an exact cut."""
def _osm_bbox(cas: Cas, manifests: Iterable[_history.Manifest], utc: str, bounds: Sequence[int]) -> _osm.Spatial:
    """Select live nodes inside closed E7 bounds and ways with any such node."""

@final
class _OsmArchive:
    """Read the CAS indexes of an OSM archive after verifying its manifest."""
    def __new__(cls, cas: Cas, manifest: _history.Manifest) -> Self: ...
    def object_version(self, kind: str, oid: int | str, version: int | str) -> _osm.ObjectState:
        """Read an exact version, reporting missing versions in the observed range."""
    def object_at(self, kind: str, oid: int | str, utc: str) -> _osm.ObjectState:
        """Read an object at an inclusive UTC time or report deletion, absence or a gap."""
    def snapshot(self, utc: str) -> _osm.Snapshot:
        """Read all live versions and report uncertain versions and unresolved references."""
    def bbox(self, utc: str, bounds: Sequence[int]) -> _osm.HistorySpatial:
        """Read live nodes in closed E7 bounds and ways with a live vertex in bounds."""

_wiki_ids: tuple[str, str]
_ReleaseFields: TypeAlias = tuple[Cid, _history.Source, Cid | None, Cid, int, int, int]

def _wiki_derive(cas: Cas, data: bytes) -> _history.Projection:
    """Translate all revisions in a compressed export part."""
def _wiki_restore(cas: Cas, part: _history.Manifest | _release.Release, page: int, revision: int) -> _wiki.Revision:
    """Read an exact revision from a v1 part or v2 release."""
def _wiki_page_at(cas: Cas, part: _history.Manifest | _release.Release, page: int, utc: str) -> _wiki.Revision | None:
    """Find the last revision through an inclusive UTC cutoff."""
def _wiki_open(cas: Cas, cid: Cid) -> _ReleaseFields:
    """Read and validate the named release manifest."""
def _wiki_ingest(cas: Cas, pin: _history.Source, data: bytes, previous: Cid | None, interval: int | None) -> _ReleaseFields:
    """Build a release from pinned bytes, optionally reusing earlier revisions."""


_Child: TypeAlias = tuple[bytes, Literal["leaf", "directory"], Cid]

@final
class Tree:
    """One immutable v1 directory of (name, kind, CID) tuples.

    Names are unique byte components. Kind is "leaf" or "directory".
    Construction sorts by name and checks link formats without fetching
    children. Invalid names, modes, kinds or links raise ValueError.
    """
    def __new__(cls, children: Iterable[_Child], *, mode: Literal["bytes", "dasl"] = "bytes") -> Self: ...
    def __eq__(self, other: object, /) -> bool: ...
    @property
    def mode(self) -> Literal["bytes", "dasl"]:
        """The leaf mode of this directory, "bytes" for raw blocks or "dasl" for DRISL values."""
    @property
    def children(self) -> tuple[_Child, ...]:
        """The immediate children in bytewise name order."""
    def child(self, name: bytes) -> _Child | None:
        """Return the child tuple for an exact byte name, or None if absent."""
    def cid(self) -> Cid:
        """Compute this directory's DRISL BLAKE3 CID without store access."""
    def encode(self) -> bytes:
        """Encode this directory as one canonical DRISL block."""
    @staticmethod
    def decode(data: bytes) -> Tree:
        """Decode canonical v1 directory bytes without an expected CID.

        Invalid encodings and unsorted children raise IntegrityError.
        """
    @staticmethod
    def from_block(cid: Cid, data: bytes) -> Tree | None:
        """Check bytes against a BDASL CID and recognize a v1 directory.

        Raw blocks and DRISL values without the v1 tag return None.
        Bad CIDs, invalid DRISL and malformed directories raise IntegrityError.
        """
    def store(self, client: _CasClient) -> Cid:
        """Write one directory and return its DRISL BLAKE3 CID after checked readback.

        A wrong raw receipt or missing or corrupt readback raises IntegrityError.
        No children are fetched. Failure can leave a block in the store.
        """
    @staticmethod
    def load(client: _CasClient, cid: Cid) -> Tree | None:
        """Read and verify one directory by its DRISL BLAKE3 CID, or return None on a miss.

        The client reads the corresponding raw key. A bad CID, corrupt
        block or invalid directory raises IntegrityError.
        """
    def walk(self, client: _CasClient, *, max_entries: int) -> Iterator[_Child]:
        """Yield (relative byte path, kind, CID) for each descendant in depth-first order.

        Directory blocks are read and verified before yielding their paths.
        Leaf blocks are never fetched. Paths use slash separators. Each
        path counts toward max_entries, even when links repeat. Exceeding
        the limit raises ValueError. A missing directory raises StoreError.
        """

@final
class TreeSnapshot:
    """A captured directory with its original consistency and readable tree."""
    @property
    def root(self) -> Cid:
        """The CID of the captured directory."""
    @property
    def consistency(self) -> str:
        """The original capture guarantee, not strengthened by later reads."""

_TreePath: TypeAlias = str | PathLike[str]
_TreeSource: TypeAlias = _TreePath | Vfs | TreeSnapshot
def _tree_capabilities(source: _TreeSource, quiescent: bool) -> str: ...
def _tree_snapshot(source: _TreeSource, require: str, quiescent: bool) -> TreeSnapshot: ...
def _tree_hash(path: _TreePath, require: str, quiescent: bool, layout: bool) -> tuple[Literal["file-bytes", "tree-root", "layout-manifest"], Cid, str]: ...
def _tree_copy(cas: Cas, source: _TreeSource, request_id: str, require: str, quiescent: bool) -> tuple[Cid, str, int, int]: ...
def _tree_restore(source: Vfs | TreeSnapshot, path: _TreePath) -> None: ...

@final
class BlockTransfer:
    """Exchange missing blocks with a cumulative count and byte limit.

    Keep one instance per endpoint across batches. Bounds are inclusive and
    count payload bytes only. Exceeded limits raise OverflowError. Invalid
    selections, blocks or receipts raise IntegrityError. Missing source
    blocks raise StoreError. Providers receive full CIDs on reads.
    """
    def __new__(
        cls, *, max_offer: int, max_batch_bytes: int, max_blocks: int, max_bytes: int,
        max_block_bytes: int,
    ) -> Self: ...
    def missing(self, client: _CasClient, offered: Iterable[Cid]) -> list[Cid]:
        """Probe distinct CIDs in order. Pass only keys already permitted for lookup."""
    def send(
        self, source: _CasClient | Mapping[Cid, bytes], offered: Iterable[Cid], missing: Iterable[Cid],
    ) -> list[bytes]:
        """Check the ordered subset before fetching and verifying its payload.

        The source can be a client or a mapping from full CIDs to bytes.
        A nonempty send requires a receipt before the next batch.
        """
    def acknowledge(self, receipt: Iterable[Cid]) -> None:
        """Require the previous send's exact full CIDs in order."""
    def receive(self, client: _CasClient, requested: Iterable[Cid], blocks: list[bytes]) -> list[Cid]:
        """Check every block against the local request before writing any of them.

        Return the full requested CIDs after checking every raw write receipt.
        A store failure can leave partial writes and consumes the batch budget.
        """

def verify_closure(
    client: _CasClient, roots: Iterable[Cid], *, max_blocks: int, max_bytes: int,
    max_block_bytes: int, max_depth: int,
) -> list[Cid]:
    """Verify the entire graph from trusted roots and return child-first CIDs.

    Count each full CID once. max_depth bounds edges on every path, including
    shared subtrees. max_blocks also bounds the input root count. Providers
    receive full CIDs. Exceeded bounds raise OverflowError, absent blocks
    raise StoreError and invalid blocks raise IntegrityError.
    """

def read_path(
    client: _CasClient, root: Cid, path: Iterable[Cid], *, max_blocks: int,
    max_bytes: int, max_block_bytes: int,
) -> bytes:
    """Return verified bytes at the end of a path starting at a trusted root.

    Include the root in the path. Check each full CID against its parent's
    native links before reading it. Limits count the whole path. Exceeded
    bounds raise OverflowError, absent blocks raise StoreError and invalid
    paths or blocks raise IntegrityError.
    """

@final
class WriteBatch:
    """Buffer writes privately while building a graph of content-addressed blocks.

    Use one batch per publication. The store sees its own writes and reads
    other blocks through upstream. Put a shared cache on upstream so it only
    retains acknowledged writes. Publish links only after flush succeeds.

    Each distinct pending block costs its length plus 32 bytes. Writes
    that do not fit go straight to upstream. Dropping a batch discards any
    unflushed blocks. Failed operations may leave unreferenced blocks upstream.
    """
    def __new__(cls, upstream: _CasClient, *, max_bytes: int) -> Self: ...
    @property
    def store(self) -> Cas:
        """A native store whose buffered write receipts are provisional until flush."""
    def flush(self) -> int:
        """Store pending blocks, check every receipt and return the number flushed.

        Finish writing before calling flush. A failed flush retains the pending
        blocks and does not authorize publication.
        """

@final
class BlockRead:
    """The result for one CID in a verified batch."""
    @property
    def cid(self) -> Cid:
        """The requested CID, including its codec."""
    @property
    def status(self) -> Literal["verified", "missing", "corrupt"]:
        """One of "verified", "missing" or "corrupt"."""
    @property
    def data(self) -> bytes | None:
        """The verified bytes, or None for a missing or corrupt block."""

def verify_blocks(
    cids: Sequence[Cid], blocks: Sequence[bytes | None], *, max_bytes: int,
) -> list[BlockRead]:
    """Check supplied bytes in CID order, including duplicates, without store access.

    Supply None for a missing block. A wrong count raises IntegrityError.
    Every occurrence, even corrupt data, counts toward max_bytes. Exceeding
    it raises OverflowError and returns no partial result.
    """
def read_many(client: _CasClient, cids: Sequence[Cid], *, max_bytes: int) -> list[BlockRead]:
    """Fetch blocks and report each result in request order as verify_blocks does.

    Fetch each distinct CID once in first-occurrence order, using get_many
    with max_bytes when available, otherwise get. Each occurrence counts
    toward max_bytes, including corrupt bytes. Pass the source directly.
    Provider errors, including failures raised by a verifying client, abort
    the batch. Only returned bytes can be classified as corrupt.
    """

@disjoint_base
class VerifiedCas:
    """Check a client's write receipts and the bytes of every read."""
    def __new__(cls, client: _CasClient) -> Self: ...
    def put(self, data: bytes, /) -> Cid:
        """Store data and require its exact raw BLAKE3 write receipt."""
    def get(self, cid: Cid, /) -> bytes | None:
        """Verify returned bytes against the requested CID, or return None."""
    def get_many(self, cids: Sequence[Cid], *, max_bytes: int) -> list[bytes | None]:
        """Read verified blocks in order, returning None for missing entries.

        Send distinct misses together when the upstream supports get_many.
        Each occurrence, including a cache hit, counts against `max_bytes`.
        OverflowError means the batch exceeds that limit. No partial result is
        returned. A client with only get can read a whole block before the check.
        """

class CachedCas(VerifiedCas):
    """Cache verified reads and writes for one upstream authority.

    Use a key-value cache or a writable CAS. Only a miss falls through.
    Hits bypass upstream access and availability checks. Cache errors
    propagate even after a successful upstream write.
    """
    def __new__(cls, cache: _CasClient | _Cache[Cid, bytes], upstream: _CasClient) -> Self: ...

def link(value: object, *, profile: Literal["bdasl", "strict"] = "bdasl") -> Cid:
    """Accept a raw or DRISL CID or its canonical text.

    "strict" requires SHA-256. "bdasl" also allows BLAKE3.
    Invalid links or profiles raise ValueError.
    """
def walk_blocks(
    client: _CasClient, roots: Iterable[Cid], *, max_blocks: int, max_bytes: int, window: int = 1,
) -> Iterator[tuple[Cid, bytes]]:
    """Yield each reachable CID and its verified bytes once, in breadth-first order.

    Only DRISL blocks are decoded for links. Distinct codecs count separately.
    The count includes pending links. A positive window above one batches up to
    that many pending reads within the remaining byte budget. The default reads
    one block at a time and checks the budget after each read.
    Invalid or exceeded limits raise ValueError. Missing blocks raise StoreError.
    Corrupt blocks or malformed links raise IntegrityError. Earlier blocks
    may already have been yielded. Python provider exceptions propagate unchanged.
    """
def _put_record(client: _CasClient, value: Value, validated: Value, profile: str) -> Cid: ...
def _get_record(client: _CasClient, cid: Cid, profile: str) -> Value | None: ...
def _decode_record(cid: Cid, data: bytes, profile: str) -> Value: ...

_Bounds: TypeAlias = tuple[int, int, int, int]
def _import_snapshot(client: _CasClient, directory: _TreePath, exclude: Sequence[str], bounds: _Bounds) -> Cid: ...
def _export_snapshot(client: _CasClient, root: Cid, directory: _TreePath, bounds: _Bounds) -> None: ...

_BytesLike: TypeAlias = bytes | bytearray
_SqlValue: TypeAlias = None | int | float | str | bytes
_SqlParameters: TypeAlias = Sequence[_SqlValue | bytearray] | Mapping[str, _SqlValue | bytearray]
_DigestAlgorithms: TypeAlias = Literal["sha256", "blake3", "both"]
_Item = TypeVar("_Item")
_NativeInput: TypeAlias = None | bool | int | str | _BytesLike | Cid | Value | list[_Item] | tuple[_Item, ...] | dict[str, _Item]
_Continuity: TypeAlias = Literal["files", "memory"]
_Health: TypeAlias = Literal["starting", "up", "suspending", "suspended", "ended", "missing"]
_Native: TypeAlias = None | bool | int | str | bytes | Cid | list[_Native] | dict[str, _Native]

class _BinaryReader(Protocol):
    def read(self, size: int, /) -> _BytesLike: ...

class Error(Exception):
    """The base class for Covalence errors."""
class IntegrityError(Error, ValueError):
    """A block, its CID or its encoding failed an integrity check."""
class SchemaError(Error, ValueError):
    """A typed record failed schema validation or could not round-trip through DRISL."""
class SqliteError(Error):
    """SQLite refused a statement or a database."""
class StoreError(Error, OSError):
    """The storage under a store failed."""
class MissingEventError(StoreError):
    """The store returned no block for an event link."""
class DeniedError(StoreError, PermissionError):
    """The store lacks credentials or refused access."""
class UnavailableError(StoreError, ConnectionError):
    """The storage service timed out, throttled the request or could not serve it."""
class UnsupportedError(Error, NotImplementedError):
    """Covalence or a store does not support the operation."""

@final
class DigestResult:
    """The observed byte length and requested digests, not proof of integrity.

    Results compare and hash by value.
    """
    @property
    def len(self) -> int:
        """The exact number of bytes hashed."""
    @property
    def sha256(self) -> bytes | None:
        """The 32-byte SHA-256 digest, or None if not requested."""
    @property
    def blake3(self) -> bytes | None:
        """The 32-byte BLAKE3 digest, or None if not requested."""
    @property
    def raw_sha256(self) -> Cid | None:
        """The raw SHA-256 CID, or None if SHA-256 was not requested."""
    @property
    def raw_blake3(self) -> Cid | None:
        """The raw BLAKE3 CID, or None if BLAKE3 was not requested."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class DigestAccumulator:
    """Measure bytes in order without retaining the input.

    Choose 'sha256', 'blake3' or 'both' (the default); other names raise
    ValueError. The optional max_len is an inclusive byte limit. The effective
    limit is at most 2**64 - 1 bytes, or 2**61 - 1 when computing SHA-256.

    >>> from covalence import DigestAccumulator
    >>> digest = DigestAccumulator(max_len=5)
    >>> digest.update(b'he')
    >>> digest.update(bytearray(b'llo'))
    >>> digest.finish().len
    5
    """
    def __new__(cls, algorithms: _DigestAlgorithms = "both", *, max_len: int | None = None) -> Self: ...
    def update(self, chunk: _BytesLike) -> None:
        """Hash the next bytes or bytearray, releasing the GIL while hashing.

        Exceeding the byte limit raises ValueError, hashes none of the supplied
        bytes, and prevents any later update or result. Updating after finish
        also raises ValueError.
        """
    def finish(self) -> DigestResult:
        """Return the measurement and close the accumulator.

        Raises ValueError after a limit error or if already closed.
        """

def digest_fileobj(
    source: _BinaryReader,
    /,
    *,
    algorithms: _DigestAlgorithms = "both",
    max_len: int | None = None,
) -> DigestResult:
    """Measure a binary stream from its current position through EOF in one pass.

    The source must implement read(size) and return bytes or bytearray, with
    b'' marking EOF. It is not rewound or closed. Reads are at most 64 KiB; if
    the byte limit is reached, one more byte is requested to check for EOF.
    Hashing runs without the GIL. The algorithms and limits are those of
    DigestAccumulator.

    - ValueError if the limit is exceeded or read returns too many bytes.
    - TypeError if read returns anything other than bytes or bytearray.
    - Exceptions from read pass through unchanged.

    >>> from io import BytesIO
    >>> from covalence import digest_fileobj
    >>> digest_fileobj(BytesIO(b'hello'), algorithms='blake3', max_len=5).len
    5
    """

def instrument_telemetry(*, tracer: object | None = None) -> None:
    """Record a span for each store and sandbox call with OpenTelemetry.

    Spans go to `tracer`, or else to the "covalence" tracer of the global
    provider, which logfire.configure() sets too. Each one is a child of the
    caller's current span. The README lists the spans and their attributes.

    This applies to the whole process. Calling it again replaces the tracer and
    never duplicates a span. It needs the opentelemetry-api package, and raises
    ImportError without it.
    """

def uninstrument_telemetry() -> None:
    """Stop recording spans, for example between tests.

    Spans that are open still end. Does nothing if nothing is recorded.
    """

@final
class ArchiveCodec:
    """Read and write single-root CARv2 files with raw or DRISL BLAKE3 CIDs.

    The root may be external. Duplicate sections retain their order.
    Verification checks digests without decoding payloads or following links.

    >>> from itertools import chain
    >>> from pathlib import Path
    >>> from tempfile import TemporaryDirectory
    >>> from covalence import ArchiveCodec, Cid
    >>> root = Cid.of(b"root")
    >>> blocks = [(Cid.of(b"leaf"), b"leaf"), (root, b"root")]
    >>> limits = dict(max_bytes=1024, max_blocks=1)
    >>> source = remaining = iter(blocks)
    >>> received = []
    >>> with TemporaryDirectory() as directory:
    ...     path = Path(directory) / "chunk.car"
    ...     while True:
    ...         cids, pending = ArchiveCodec.write_chunk(path, root, remaining, **limits)
    ...         if cids:
    ...             received.extend(ArchiveCodec.iter_verified(path, root, max_index_bytes=0, **limits))
    ...         if pending is None:
    ...             break
    ...         remaining = chain([pending], source)
    >>> received == blocks
    True
    """
    @staticmethod
    def iter_verified(
        path: str | PathLike[str], root: Cid, *, max_bytes: int, max_blocks: int, max_index_bytes: int
    ) -> Iterator[tuple[Cid, bytes]]:
        """Open a CARv2 file and yield each verified (CID, bytes) pair.

        The canonical header must name only root. max_bytes includes framing
        and padding before the optional index. max_blocks counts duplicates.
        Indexed reads retain a CID and offset per section and buffer the
        index up to its file extent, subject to max_index_bytes.
        Exhaust the iterator to check index entries, coverage and file metadata.
        Invalid input or exceeded limits raise ValueError. Earlier verified
        blocks may already have been yielded. File errors raise OSError.
        Keep the file unchanged while reading.
        """
    @staticmethod
    def write_chunk(
        path: str | PathLike[str],
        root: Cid,
        blocks: Iterator[tuple[Cid, bytes]],
        *,
        max_bytes: int,
        max_blocks: int,
    ) -> tuple[list[Cid], tuple[Cid, bytes] | None]:
        """Write one verified, unindexed CARv2 chunk and return (cids, pending).

        Both limits must be positive. max_bytes includes all framing.
        Prepend pending to the remaining iterator for the next call unless
        it is None. Only written blocks have been verified. Empty input
        returns ([], None) without touching path.

        An oversized block or bad digest raises ValueError. File errors raise
        OSError. The file is replaced only on success. Consumed input is lost
        on failure.
        """

@final
class Codec:
    """A CID's codec, which says how its bytes are encoded.

    `Codec(name)` takes "raw", "dag-cbor" (or "drisl") or "git-raw"; other
    names raise ValueError. `from_code` takes any multicodec code. Codecs
    compare and hash by code.

    >>> from covalence import Codec
    >>> Codec('drisl')
    Codec('dag-cbor')
    >>> Codec('raw').code
    85
    >>> Codec.from_code(0x99).name is None
    True
    """
    def __new__(cls, name: str) -> Self: ...
    @staticmethod
    def from_code(code: int) -> Codec:
        """The codec with multicodec code `code`, named or not.

        - A code from 2**63 to 2**64 - 1 raises ValueError.
        - A negative code, or one of 2**64 or more, raises OverflowError.
        """
    @property
    def name(self) -> str | None:
        """The codec's name, or None if Covalence has none for it."""
    @property
    def code(self) -> int:
        """The multicodec code."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Hash:
    """A CID's hash function.

    `Hash(name)` takes a multicodec name ("sha1", "sha2-256", "sha2-512",
    "sha3-256", "blake3") or a `hashlib` name ("sha256", "sha512",
    "sha3_256"); other names raise ValueError. `from_code` takes any
    multicodec code. Hashes compare and hash by code.

    >>> from covalence import Hash
    >>> Hash('sha2-256')
    Hash('sha256')
    >>> Hash('blake3').code
    30
    """
    def __new__(cls, name: str) -> Self: ...
    @staticmethod
    def from_code(code: int) -> Hash:
        """The hash with multicodec code `code`, named or not.

        - A code from 2**63 to 2**64 - 1 raises ValueError.
        - A negative code, or one of 2**64 or more, raises OverflowError.
        """
    @property
    def name(self) -> str | None:
        """The hash's name, or None if Covalence has none for it."""
    @property
    def code(self) -> int:
        """The multicodec code."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Cid:
    """A content identifier: a CIDv1 with a digest of at most 64 bytes.

    `Cid(cid)` parses text or binary, as `from_text` or `from_bytes` does.
    `str` gives the text and `bytes` the binary form. CIDs compare and hash
    by value, and match as `Cid(codec, hash, digest)`.

    >>> from covalence import Cid
    >>> cid = Cid.of(b'hello', 'sha256')
    >>> Cid(str(cid)) == Cid(bytes(cid)) == cid
    True
    >>> cid.codec, cid.hash
    (Codec('raw'), Hash('sha256'))
    """
    __match_args__ = ("codec", "hash", "digest")
    def __new__(cls, cid: str | _BytesLike) -> Self: ...
    @staticmethod
    def from_text(text: str) -> Cid:
        """Parse a CID's text: lowercase base32 with a `b` prefix.

        Invalid text raises ValueError.
        """
    @staticmethod
    def from_bytes(data: _BytesLike) -> Cid:
        """Parse a CID's binary form.

        Invalid bytes raise ValueError.
        """
    @staticmethod
    def from_parts(codec: Codec | str, hash: Hash | str, digest: _BytesLike) -> Cid:
        """The CID made of `codec`, `hash` and `digest`.

        The codec and hash may be objects or names. The digest is not checked
        against the hash; one over 64 bytes raises ValueError.
        """
    @staticmethod
    def of(data: _BytesLike, hash: Hash | str | None = None, codec: Codec | str | None = None) -> Cid:
        """The CID of `data`, hashed with `hash` and labelled with `codec`.

        The defaults are BLAKE3 and raw. Covalence computes SHA-1, SHA-256,
        SHA-512, SHA3-256 and BLAKE3; another hash raises UnsupportedError.
        """
    @staticmethod
    def of_file(path: str | PathLike[str]) -> Cid:
        """The raw BLAKE3 CID of the file at `path`, as `Cas.put_file` stores it.

        Reads the file without holding it in memory.
        """
    @staticmethod
    def of_fileobj(file: BinaryIO, *, max_bytes: int, expected_length: int | None = None) -> Cid:
        """The raw BLAKE3 CID of a seekable binary file object, without storing it.

        - Reads once from offset zero, requesting at most 1 MiB at once,
          without holding the complete file in memory.
        - `max_bytes` bounds the accepted source length. If given,
          `expected_length` must not exceed it and must match the source exactly.
          A length violation raises ValueError. Reads at most one extra byte
          to check the end.
        - Calls `seek(0)` and `read(n)`. `seek` must return zero; `read` must
          return bytes or bytearray, at most `n` bytes. Short reads are allowed;
          empty bytes end the source. Source exceptions propagate unchanged.
        - Never closes the source. On success its position is at EOF.
          The caller must keep it unchanged and exclusively owned until this
          returns. This does not create a filesystem snapshot.
        """
    def to_raw(self) -> Cid:
        """The CID with the same hash and digest and the raw codec."""
    def __bytes__(self) -> bytes:
        """The binary form."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...
    @property
    def codec(self) -> Codec:
        """The codec."""
    @property
    def hash(self) -> Hash:
        """The hash function."""
    @property
    def digest(self) -> bytes:
        """The digest."""

@final
class Value:
    """A DASL value: null, bool, integer, bytes, string, list, map or link.

    Map keys are strings. `Value(value)` takes None, bool, int, str, bytes,
    `Cid`, `Value`, and lists, tuples and dicts with str keys of them. It
    checks the same rules as `decode`:

    - Links must be DASL CIDs: raw or DRISL, with a SHA-256 or BLAKE3 digest.
    - Integers outside i64, floats and nesting deeper than 126 raise
      ValueError.

    Other types raise TypeError. Values compare and hash by value.

    >>> from covalence import Value
    >>> value = Value({'a': [1, b'x']})
    >>> Value.decode(value.encode()) == value
    True
    >>> value.to_json()
    '{"a":[1,{"$bytes":"eA"}]}'
    """
    def __new__(cls, value: _NativeInput[_Item]) -> Self: ...
    @property
    def kind(self) -> Literal["null", "bool", "integer", "bytes", "string", "list", "map", "link"]:
        """The kind of value, as a string.

        One of "null", "bool", "integer", "bytes", "string", "list", "map" or
        "link".

        >>> from covalence import Value
        >>> Value([1, 'a']).kind
        'list'
        """
    def to_native(self) -> _Native:
        """The value as None, bool, int, str, bytes, `Cid`, lists and dicts."""
    def encode(self) -> bytes:
        """The DRISL encoding."""
    @staticmethod
    def decode(data: _BytesLike, *, profile: Literal["lenient", "strict", "bdasl"] = "lenient") -> Value:
        """Decode exactly one DRISL value.

        `profile` is `"lenient"` by default. `"strict"` requires SHA-256 links,
        and `"bdasl"` also allows BLAKE3 links. Invalid input raises ValueError.
        """
    def to_json(self) -> str:
        """The value as ATProto JSON.

        Links become `{"$link": "<CID>"}` and bytes `{"$bytes": "<base64>"}`.
        """
    @staticmethod
    def from_json(text: str) -> Value:
        """Parse ATProto JSON, as `to_json` writes it.

        Invalid JSON raises ValueError.

        >>> from covalence import Value
        >>> Value.from_json('{"a": {"$bytes": "eA"}}') == Value({'a': b'x'})
        True
        """
    def cid(self, hash: Hash | str | None = None) -> Cid:
        """The DRISL CID of this value, hashed with BLAKE3 or SHA-256.

        Pass a Hash or its name. The default is BLAKE3, as in `Cas.put_value`.
        Other hashes raise ValueError. The choice leaves embedded links unchanged.
        """
    def links(self) -> list[Cid]:
        """The CIDs the value links to, in encoding order, with repeats."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Kv:
    """A store of byte values under byte keys.

    Build one with `memory` or `s3`. A failure of the storage underneath
    raises StoreError.

    >>> from covalence import Kv
    >>> kv = Kv.memory()
    >>> kv.put(b'key', b'value')
    >>> kv.get(b'key'), kv.get(b'other'), kv.exists(b'key')
    (b'value', None, True)
    """
    @staticmethod
    def memory() -> Kv:
        """A new, empty store in memory."""
    @staticmethod
    def s3(location: str, prefix: str | None = None, *, region: str | None = None, profile: str | None = None, concurrency: int | None = None, upload_buffer_bytes: int | None = None) -> Kv:
        """A store in S3, configured as the AWS SDKs are.

        `location` is an `s3://bucket/prefix/` URL, or a bucket name with
        `prefix`. `region` and `profile` override the SDK configuration.
        `concurrency` is how many parts or read ranges of one value move at
        once (16 by default; 0 counts as 1). Upload parts start at 8 MiB and
        grow when needed to keep to 10,000 parts; read ranges stay at 8 MiB.

        `upload_buffer_bytes` optionally caps aggregate upload payload
        reservations across calls sharing this store. An upload reserves the
        smaller of its length and its part size times its worker count before
        reading its source, allocating parts or sending requests. Insufficient
        capacity raises StoreError immediately; zero admits only empty uploads.
        Reservations last through retries and cleanup. Caller-owned sources,
        read buffers, allocator overhead, HTTP/TLS buffers and metadata are
        additional memory; this is not an RSS limit. Already owned values also
        reserve their planned payload, though their parts share that allocation.

        - An invalid location, a URL with `prefix` too, or no region raises
          ValueError.
        - Keys must be UTF-8 with non-empty `/`-separated segments other than
          `.` and `..`; other keys raise StoreError.
        - Credentials are fetched at the first request; missing or failed
          credentials raise StoreError then.
        - A 403 without `s3:ListBucket` raises DeniedError. A bare HEAD 404
          counts as a miss even if the bucket itself is missing. GET reports
          absence only for a 404 identifying NoSuchKey.
        """
    def get(self, key: _BytesLike) -> bytes | None:
        """The value under `key`, or None if there is none."""
    def put(self, key: _BytesLike, value: _BytesLike) -> None:
        """Store `value` under `key`, replacing any value there."""
    def exists(self, key: _BytesLike) -> bool:
        """Whether there is a value under `key`, without reading it."""

@disjoint_base
class Blob:
    """Bytes read whole or by range, not checked except by `fact`.

    - `Blob(data)` holds a snapshot of `data` in memory.
    - `Blob(blob)` shares `blob`'s source.
    - Copies keep their class and share the source.

    Its methods are not virtual: a Python subclass's overrides change what
    Python callers see, but `fact` and `slice` read the Rust blob underneath.

    >>> from covalence import Blob
    >>> blob = Blob(b'hello world')
    >>> blob.size(), blob.slice(6, 5).read_all()
    (11, b'world')
    """
    def __new__(cls, data: _BytesLike | Blob) -> Self: ...
    def size(self) -> int:
        """The size in bytes, as the blob reports it."""
    def read_range(self, start: int, length: int) -> bytes:
        """Up to `length` bytes from `start`; fewer at the end, and none past it.

        >>> from covalence import Blob
        >>> blob = Blob(b'hello')
        >>> blob.read_range(1, 3)
        b'ell'
        >>> blob.read_range(4, 10)
        b'o'
        >>> blob.read_range(5, 1)
        b''
        """
    def read_all(self) -> bytes:
        """All the bytes."""
    def slice(self, start: int, length: int) -> Blob:
        """Up to `length` bytes from `start`, as a blob over the same bytes."""
    def fact(self, cid: Cid) -> BlobFact | None:
        """A checked fact for exactly `cid`, or None if the bytes do not hash to it.

        - A CID with a digest over 32 bytes, such as SHA-512's, raises
          ValueError.
        - Covalence checks SHA-1, SHA-256, SHA3-256 and BLAKE3. Another hash,
          or a digest length the hash does not give, raises UnsupportedError.

        >>> from covalence import Blob, Cid
        >>> blob = Blob(b'hello')
        >>> fact = blob.fact(Cid.of(b'hello', 'sha256'))
        >>> fact.cid == Cid.of(b'hello', 'sha256'), fact.data
        (True, b'hello')
        >>> fact.fact(Cid.of(b'hello', 'sha256', 'drisl')).cid.codec.name
        'dag-cbor'
        >>> blob.fact(Cid.of(b'other')) is None
        True
        """
    def __copy__(self) -> Self:
        """A blob of the same class over the same source."""
    def __deepcopy__(self, memo: dict[int, object], /) -> Self:
        """A blob of the same class over the same source: blobs are read-only."""

@final
class BlobFact(Blob, Fact):
    """Bytes and a CID they hash to: a `Fact`, and a blob of those bytes.

    Facts are equal when their CIDs and bytes are, and hash by CID. This
    class cannot be subclassed.

    >>> from covalence import BlobFact, Cid
    >>> fact = BlobFact.of(b'hello')
    >>> fact.cid == Cid.of(b'hello'), fact.data, fact.value()
    (True, b'hello', Value(b'hello'))
    """
    @staticmethod
    def of(data: _BytesLike) -> BlobFact:
        """The fact of `data` and its raw BLAKE3 CID."""
    @property
    def cid(self) -> Cid:
        """The CID the bytes hash to."""
    @property
    def data(self) -> bytes:
        """The bytes."""
    def value(self) -> Value:
        """The bytes decoded as the CID's codec says.

        - DRISL bytes decode to their value; invalid DRISL raises ValueError.
        - Raw bytes become a bytes `Value`.
        - Another codec raises UnsupportedError.
        """
    def __copy__(self) -> Self:
        """A fact over the same source."""
    def __deepcopy__(self, memo: dict[int, object], /) -> Self:
        """A fact over the same source: facts are read-only."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Cas:
    """A content-addressed store, which finds bytes by their CIDs.

    Build one with `memory`, `sqlite_simple`, `fossil`, `fossil_repository`,
    `http` or `kv`. `sqlite` is an alias for `sqlite_simple`. Writable stores'
    `put` returns the raw BLAKE3 CID of the bytes, and a BLAKE3 CID with
    another codec finds the same bytes.

    - A CID with a digest over 32 bytes raises ValueError.
    - A failed check raises IntegrityError.
    - A failure of the storage underneath raises StoreError.

    >>> from covalence import Cas, Cid
    >>> cas = Cas.memory()
    >>> cid = cas.put(b'hello')
    >>> cid == Cid.of(b'hello'), cas.get(cid)
    (True, b'hello')
    >>> cas.missing([cid, Cid.of(b'other')]) == [Cid.of(b'other')]
    True
    """
    @staticmethod
    def http(url: str, *, bearer: str, max_bytes: int = ..., max_concurrency: int | None = None) -> Cas:
        """Open a bearer-authenticated HTTP block store.

        Use an HTTPS base URL without credentials, query or fragment. HTTP
        is allowed only on 127.0.0.1 for local tests. Redirects are disabled.
        Raw and DRISL BLAKE3 CIDs use the same raw CID path under the base.
        Each PUT requires a 201 response and a verified GET of the block.
        Blocks larger than `max_bytes` (default 32 MiB) raise StoreError.
        Set a positive `max_concurrency` to share that many workers and idle
        connections across `get_many` and `put_many`. Batches run serially by
        default. Single reads and writes run outside the batch pool.
        """
    @staticmethod
    def memory() -> Cas:
        """A new, empty store in memory."""
    @staticmethod
    def sqlite(path: str | PathLike[str] | None = None, *, read_only: bool = False) -> Cas:
        """A simple SQLite store, as `sqlite_simple(path, read_only=read_only)` makes."""
    @staticmethod
    def sqlite_simple(path: str | PathLike[str] | None = None, *, read_only: bool = False) -> Cas:
        """A simple SQLite store at `path`, or in memory without one.

        Keeps uncompressed blobs in the original Covalence SQLite format.
        In writable mode, `":memory:"` opens a private in-memory store and an
        empty string opens a private temporary database. SQLite interprets
        paths starting with `file:` as URIs.
        With `read_only=True`, requires an existing path and rejects writes
        with UnsupportedError. A missing path raises ValueError; a missing or
        invalid file raises StoreError. Read-only opens preserve file settings.
        """
    @staticmethod
    def fossil(path: str | PathLike[str] | None = None, *, read_only: bool = False) -> Cas:
        """A compressed SQLite store at `path`, or in memory without one.

        Uses Fossil's blob encoding in a Covalence database. It is not a
        complete Fossil repository. Open an existing Fossil repository with
        `fossil_repository`.
        Blobs above 64 MiB raise StoreError.
        With `read_only=True`, requires an existing path and rejects writes
        with UnsupportedError. A missing path raises ValueError; a missing or
        invalid file raises StoreError. Read-only opens preserve file settings.
        """
    @staticmethod
    def fossil_repository(path: str | PathLike[str]) -> Cas:
        """Read blobs from an existing Fossil repository at `path`.

        Opens the repository read-only, without changing it. Raw SHA-1 and
        SHA3-256 CIDs address Fossil artifacts by their native hashes.
        Writes raise UnsupportedError; a missing or invalid repository
        raises StoreError.
        Decoding above 64 MiB per fulltext or delta program, or beyond 128
        delta links, raises StoreError. Ranges decode the complete artifact.
        """
    @staticmethod
    def kv(kv: Kv, prefix: str | None = None, *, compression: Literal["identity", "gzip", "deflate", "zstd", "br"] | None = "identity", level: int = 3) -> Cas:
        """A store of blocks in `kv`, with optional compression.

        - `compression="identity"` (the default) and `compression=None` store
          unchanged bytes under `prefix/blake3/<digest>/bytes`; without a prefix,
          the key is `blake3/<digest>/bytes`.
        - The digest is the BLAKE3 digest in lowercase unpadded base32.
        - A trailing `/` on `prefix` is optional; an invalid prefix raises
          ValueError.
        - `compression="zstd"` stores Zstandard frames under `bytes.zst`,
          keeping CIDs of the uncompressed bytes. `level` sets its compression
          level; zero selects the default and other levels clamp to the supported
          range.
        - `compression="deflate"` stores RFC 1950 zlib-wrapped DEFLATE under
          `bytes.deflate`, compatible with Python `zlib` and the browser's
          `CompressionStream("deflate")`. This is not raw DEFLATE.
        - `compression="gzip"` stores RFC 1952 gzip under `bytes.gz`, compatible
          with Python `gzip` and the browser's `CompressionStream("gzip")`.
        - `compression="br"` stores RFC 7932 Brotli under `bytes.br`. Its HTTP
          token is `br`; the Compression Streams API calls it `"brotli"`, where
          supported. Brotli levels clamp to 0 through 11; zero is the fastest.
        - Deflate and gzip levels clamp to 0 through 9; zero disables compression
          while retaining the wrapper. `level` defaults to 3 for every codec.
          Other compression names raise ValueError. Each codec has separate keys.
          Python wheels include all codecs; using one disabled in a custom Rust
          build raises UnsupportedError.
        - Deflate and gzip reads require one stream or member, validate checksums
          and reject trailing data, following the browser compression profile.
          Brotli reads require one complete stream and reject trailing data.
        - Compressed streaming writes stage a complete frame on temporary disk
          before storage. Reads stream through the backend; sizes and ranges
          decode the complete frame, retaining only the requested output.
        - Never replaces a block `kv` already holds: on `Kv.s3` each write is
          conditional, so concurrent writers of one block race safely.
        """
    def put_map(self, entries: Sequence[tuple[bytes, Value]]) -> Cid:
        """Store a Prolly map of strictly increasing byte keys and return its root CID."""
    def map_get(self, root: Cid, key: bytes) -> Value | None:
        """Read a checked path in a Prolly map, returning None for an absent key."""
    def _history_rows(self, root: Cid) -> list[tuple[bytes, Value]]:
        """Read all checked history map rows in key order."""
    def _history_lookup(self, root: Cid, key: bytes) -> tuple[Value | None, int, int]:
        """Read one checked map path and return its value, block count and byte count."""
    def put(self, data: _BytesLike) -> Cid:
        """Store `data` and return its raw BLAKE3 CID.

        Checks that the store keeps the data under that CID.
        """
    def put_many(self, values: Sequence[_BytesLike]) -> list[Cid]:
        """Store each of `values` and return their raw BLAKE3 CIDs, in order.

        Checks that the store keeps each under its CID. SQLite writes the
        batch in one transaction. HTTP can store blocks concurrently. On
        error, some blocks may be stored.
        """
    def put_value(self, value: _NativeInput[_Item], *, profile: Literal["strict", "bdasl"] = "strict") -> Cid:
        """Store the DRISL encoding of `value` and return its DRISL CID.

        `profile` is `"strict"` by default. Pass `"bdasl"` to allow BLAKE3 links.
        The CID is hashed with BLAKE3, so it is `Value(value).cid()`.
        """
    def put_file(self, path: str | PathLike[str]) -> Cid:
        """Store the file at `path` and return its raw BLAKE3 CID.

        Checks that the store keeps the file under that CID.

        - Reads the file twice, to hash it and to store it, and stores only
          the bytes it hashed. If they changed in between it raises
          IntegrityError, and if the file got shorter OSError, storing nothing.
        - `Cas.kv` over `Kv.s3` streams the file; other stores read it into
          memory.
        """
    def put_fileobj(self, file: BinaryIO, *, max_bytes: int, expected_length: int | None = None) -> Cid:
        """Store a seekable binary file object and return its raw BLAKE3 CID.

        - Reads from offset zero twice, to hash and store the same source.
          The caller must keep the source unchanged and exclusively owned
          until this returns. This does not create a filesystem snapshot.
        - `max_bytes` bounds the accepted source length. If given,
          `expected_length` must not exceed it and must match the source exactly.
          A length violation raises ValueError before a new block is published.
          Reads at most one extra byte per pass to check the end.
        - Calls `seek(0)` and `read(n)`, requesting at most 1 MiB at once.
          `seek` must return zero; `read` must return bytes or bytearray,
          at most `n` bytes. Short reads are allowed; empty bytes end the source.
        - Checks both complete passes, even if the store reuses a block.
          Changed bytes raise IntegrityError. Reusing a block does not verify
          the bytes already stored there; use a checked read when that is needed.
        - Never closes the source. On success its position is at EOF.
          Source exceptions propagate unchanged; if storage cleanup also fails,
          raises StoreError with the source exception as its `__cause__`.
        - The byte limit does not bound backend memory. `Cas.kv` over `Kv.s3`
          streams with its configured concurrency; other stores may hold the
          complete block in memory.
        """
    def put_from(self, cid: Cid, chunks: Iterable[_BytesLike], length: int) -> Cid:
        """Store a block identified by `cid` from `chunks` and return its raw BLAKE3 CID.

        For bytes that arrive in pieces, such as a request body, without
        holding them all at once.

        - `cid` must be a BLAKE3 CID of any codec; another hash raises
          ValueError.
        - Reads and checks every byte, even if the block already exists, so
          success shows the caller had the bytes, not only the CID.
        - `chunks` yields bytes or bytearray. Its bytes must match `length` and
          `cid`, and the iterable must end there.
        - A hash mismatch raises IntegrityError; too few or too many bytes
          raises ValueError; a source exception propagates unchanged. These
          failures publish no new block.
          If cleanup also fails, raises StoreError with the source exception
          as its `__cause__` and the cleanup failure in its message.
        - `Cas.kv` over `Kv.s3` streams the bytes up in parts, holding about as
          many parts as upload at once; other stores hold them in memory.
        """
    def get(self, cid: Cid) -> bytes | None:
        """The bytes under `cid`, checked against it, or None if missing."""
    def get_many(self, cids: Sequence[Cid], *, max_bytes: int) -> list[bytes | None]:
        """Read verified blocks in order, returning None for missing entries.

        Each occurrence counts against `max_bytes`. Exceeding the total raises
        OverflowError. A failed read returns no partial batch. HTTP charges the
        declared length or each streamed chunk before buffering it. Other stores
        can read a whole block before checking the limit.
        """
    def erase(self, cids: Sequence[Cid]) -> None:
        """Remove the bytes of blocks from this store for good, whoever stored them.

        For data that must not be kept, such as a record its owner deleted.

        - A block is stored once however many objects link to it, under every
          codec, so erasing it takes it from all of them. Check first that
          nothing live links to it.
        - `cids` must be BLAKE3 CIDs; another hash raises ValueError.
        - Success means the store no longer holds the bytes. Missing blocks are
          not an error, so a call that failed partway can be repeated.
        - `Cas.memory`, `Cas.sqlite` and `Cas.kv` over `Kv.memory` or `Kv.s3`
          support it. Other stores raise UnsupportedError.
        - SQLite rewrites its whole file in each call. Erase many blocks at once.
        - On S3 this deletes every version of each object and its delete
          markers. It needs the permissions `s3:ListBucketVersions` and
          `s3:DeleteObjectVersion`.
        - It reaches this store only, not caches, replicas, backups or readers
          that already have the bytes. A concurrent writer can store them again.
        """
    def get_file(self, cid: Cid, path: str | PathLike[str]) -> int | None:
        """Write the bytes under `cid` to the file at `path` and return their length.

        Returns None if missing.

        - Checks the bytes against `cid` in a temporary file beside `path`,
          which replaces `path` only once the check passes. A missing CID or a
          failure leaves `path` as it was.
        - `Cas.kv` over `Kv.s3` streams the bytes; other stores hold them in
          memory.
        """
    def get_to(self, cid: Cid, writer: _SupportsWrite[bytes], *, max_bytes: int, expected_length: int | None = None) -> int | None:
        """Write a block to a binary file object, checking its CID and byte limits.

        Returns the written length, or None if missing.

        - `max_bytes` bounds bytes accepted by `writer.write`. If given,
          `expected_length` must not exceed it and must match the block exactly.
          A length violation raises ValueError.
        - Calls `write(bytes)` with at most 1 MiB at once. It must return an
          integer from one to the offered length. Short writes are allowed.
          Never seeks, flushes or closes the writer.
        - A successful return checks all bytes against `cid`. On failure the
          writer may contain a partial or unchecked block; use private staging
          and publish it only after success. Writer exceptions propagate unchanged.
          If backend cleanup also fails, raises StoreError with the writer
          exception as its `__cause__`.
        - The byte limit bounds output, not backend memory. `Cas.kv` over
          `Kv.s3` streams with its configured concurrency; other stores may
          fetch the complete block before writing any bytes.
        """
    def size(self, cid: Cid) -> int | None:
        """The size in bytes of the value under `cid`, as the store vouches for it.

        None if missing. No store checks sizes yet.
        """
    def get_range(self, cid: Cid, start: int, length: int) -> bytes | None:
        """Up to `length` bytes from `start`, as the store vouches for them.

        None if missing. `Cas.http` verifies the whole block before slicing.

        >>> from covalence import Cas
        >>> cas = Cas.memory()
        >>> cid = cas.put(b'hello')
        >>> cas.size(cid)
        5
        >>> cas.get_range(cid, 1, 3)
        b'ell'
        >>> cas.get_range(cid, 4, 10)
        b'o'
        >>> cas.get_range(cid, 5, 1)
        b''
        """
    def size_unchecked(self, cid: Cid) -> int | None:
        """The unchecked size in bytes of the value under `cid`, or None if missing."""
    def get_range_unchecked(self, cid: Cid, start: int, length: int) -> bytes | None:
        """Up to `length` bytes from `start`, unchecked, or None if missing."""
    def get_fact(self, cid: Cid) -> BlobFact | None:
        """The bytes under `cid` as a checked `BlobFact` for `cid`, or None if missing."""
    def has(self, cid: Cid) -> bool:
        """Whether the store holds bytes for `cid`, without checking their integrity.

        - SQLite stores check their indexes, without reading the bytes.
        - `Cas.kv` asks its `Kv` whether the key exists (a HEAD on S3).
        - `Cas.memory` looks the bytes up in memory.
        """
    def missing(self, cids: Sequence[Cid]) -> list[Cid]:
        """Those of `cids` the store lacks, in order, as `has` finds them."""
    def info(self) -> _Native:
        """What the store says about itself, for debugging: None or a dict."""
    def stats(self) -> _Native:
        """Whatever the store counts, for debugging: None or a dict."""

def _fold_revisions(
    rows: list[tuple[int, int, int]],
    extract: Callable[[list[int]], Sequence[tuple[int, _Item] | None]],
) -> list[_Item]:
    """Select projections by batch offsets and interned group numbers."""

def encode_key(key: Iterable[int | str | None]) -> bytes:
    """Encode an iterable of nulls, signed 64-bit integers and text in key order.

    None sorts first. Booleans encode as integers. Text uses UTF-8 without
    normalization. Other components raise TypeError and integers outside
    the signed 64-bit range raise OverflowError.
    """

@final
class Batch:
    """Plan an ordered fold from pairs of event positions and row names.

    Positions are strictly increasing unsigned 64-bit integers. Gaps are allowed.
    """
    def __new__(cls, events: Iterable[tuple[int, Sequence[str]]]) -> Self: ...
    @property
    def dependencies(self) -> tuple[str, ...]:
        """All required row names, sorted and deduplicated across events."""
    def fold(
        self,
        initial: dict[str, bytes | None],
        reduce: Callable[[int, dict[str, bytes | None]], dict[str, bytes | None]],
    ) -> list[tuple[str, bytes | None, bytes | None]]:
        """Return changed (name, before, after) triples sorted by name.

        Supply exactly one initial value per dependency, using None for absence.
        The reducer receives each position and its declared rows, with earlier
        writes applied. Return just the writes, using None for deletion.
        Undeclared writes and incomplete or extra initial rows raise ValueError.
        Callback errors propagate unchanged.
        """

def event_key(position: int) -> bytes:
    """Encode an unsigned 64-bit position as e/ and eight big-endian bytes."""
def subject_key(subject: str) -> bytes:
    """Encode a subject or subject prefix as s/ and its exact UTF-8 bytes."""

_Project: TypeAlias = Callable[[int, Cid, Value], tuple[str, _Item]]

@final
class EventIndex:
    """Read a pinned event index or create an empty one on a native Cas.

    Supply metadata when opening a root to require an exact match.
    Only "position" is reserved. Positions increase strictly from zero and may have gaps.

    Append and replay raise MissingEventError on an absent event block.
    Corrupt records or inconsistent subject heads raise IntegrityError.
    Callback exceptions propagate unchanged.
    """
    def __new__(cls, cas: Cas, root: Cid | None = None, *, metadata: Mapping[str, object] | None = None) -> Self: ...
    @property
    def root(self) -> Cid:
        """The immutable Prolly map root."""
    @property
    def position(self) -> int:
        """The last indexed position, or zero for an empty history."""
    @property
    def metadata(self) -> Value:
        """The cursor fields other than position, as a DASL map."""
    def check_anchor(self, anchor: tuple[int, Cid] | None) -> None:
        """Require a matching last (position, CID), or None for an empty history."""
    def append(self, rows: Iterable[tuple[int, Cid]], project: _Project[object]) -> Cid:
        """Check a page of new events and return a root, leaving this one pinned.

        For each verified record, project(position, cid, value) returns
        (subject, result). Only the subject is indexed. The last link for
        each subject wins. Earlier history is trusted. Supply new event CIDs.
        """
    def range(self, start: int = 1, end: int | None = None) -> Iterator[tuple[int, Cid]]:
        """Yield event links in [start, end) in append order."""
    def prefix(self, subject: str = "") -> Iterator[tuple[str, Cid]]:
        """Yield the latest links for matching subjects in UTF-8 byte order."""
    def diff(self, previous: Cid) -> Iterator[tuple[bytes, Value | None, Value | None]]:
        """Stream changes from a root with the same metadata, skipping equal subtrees."""
    def replay(self, project: _Project[_Item]) -> list[_Item]:
        """Check the entire index and return projected results in append order.

        Checks map nodes, event blocks, positions, event count and subject heads.
        Duplicate event CIDs are rejected. Use project to check the event
        schema, application identities and any required linked payloads.
        Keep callback effects local until replay succeeds.
        """

_Goal: TypeAlias = Literal["ready", "suspended", "closed"]
_State: TypeAlias = Literal["queued", "ready", "suspended", "closed"]
_Reason: TypeAlias = Literal["stopped", "expired", "failed", "lost"]

class ConflictError(Error):
    """The current state does not allow the change."""

@final
class Environment:
    """Name everything a sandbox starts from."""
    def __new__(cls, image: Cid, startup: Cid, policy: Cid) -> Self: ...
    def cid(self) -> Cid:
        """The CID of this record's canonical encoding."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate a complete DRISL map. Unknown fields are errors."""
    @property
    def image(self) -> Cid:
        """The container image record."""
    @property
    def startup(self) -> Cid:
        """The startup plan."""
    @property
    def policy(self) -> Cid:
        """The resource and network policy."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Startup:
    """Describe how a workspace is prepared before a sandbox is ready.

    Inputs map relative paths to items. They are staged in cwd, then setup
    runs there without a shell. No path repeats or contains another.
    """
    def __new__(cls, cwd: str, *, setup: Sequence[str] | None = None, inputs: Mapping[str, Cid] | None = None) -> Self: ...
    def cid(self) -> Cid:
        """The CID of this record's canonical encoding."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate a complete DRISL map. Unknown fields are errors."""
    @property
    def cwd(self) -> str:
        """The absolute working directory."""
    @property
    def setup(self) -> tuple[str, ...] | None:
        """The setup program and its arguments, or None."""
    @property
    def inputs(self) -> Mapping[str, Cid]:
        """The input items by relative path."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Gpu:
    """Name an accelerator model and how many to attach.

    The model is the provider's own word for it, such as "H100".
    """
    def __new__(cls, model: str, count: int = 1) -> Self: ...
    @property
    def model(self) -> str:
        """The model."""
    @property
    def count(self) -> int:
        """The number of devices."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Mount:
    """Place a persistent volume at an absolute path of the guest.

    The volume is a name that the operator grants, never a path on the host.
    """
    def __new__(cls, volume: str, target: str, *, read_only: bool = False) -> Self: ...
    @property
    def volume(self) -> str:
        """The granted name."""
    @property
    def target(self) -> str:
        """The path in the guest."""
    @property
    def read_only(self) -> bool:
        """Whether writes fail."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Policy:
    """Ask for resources and network access. A provider refuses what it
    cannot enforce.

    Limits and sizes are positive. Hosts are lowercase DNS names. Ask for
    either some hosts or general internet access. Without either, all
    outbound traffic is denied.

    - gpu, disk_gib and nested_docker shape the machine. nested_docker asks
      for a Docker daemon in the guest.
    - mounts name persistent volumes that the operator grants.
    - idle_seconds ends the sandbox once it is idle for that long. The
      provider decides what counts as activity.
    - suspend_on_idle suspends it instead, and keeps at least its "files", or
      its "memory" with every process too.
    - reuse_setup allows a prepared environment instead of a fresh setup.
    - extensions are your own requirements. Prefix each name with its owner,
      as in example.com/region.
    """
    def __new__(
        cls,
        *,
        cpu_millis: int,
        memory_mib: int,
        https_hosts: Sequence[str] = ...,
        internet: bool = False,
        gpu: Gpu | None = None,
        disk_gib: int | None = None,
        nested_docker: bool = False,
        mounts: Sequence[Mount] = ...,
        idle_seconds: int | None = None,
        suspend_on_idle: _Continuity | None = None,
        reuse_setup: bool = False,
        extensions: Mapping[str, str] | None = None,
    ) -> Self: ...
    def cid(self) -> Cid:
        """The CID of this record's canonical encoding."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate a complete DRISL map. Unknown fields are errors."""
    @property
    def cpu_millis(self) -> int:
        """The CPU limit in thousandths of one core."""
    @property
    def memory_mib(self) -> int:
        """The memory limit in MiB."""
    @property
    def https_hosts(self) -> tuple[str, ...]:
        """The hosts reachable over HTTPS, in byte order."""
    @property
    def internet(self) -> bool:
        """Whether it asks for general outbound internet access."""
    @property
    def gpu(self) -> Gpu | None:
        """The accelerators, or None."""
    @property
    def disk_gib(self) -> int | None:
        """The writable disk size in GiB, without mounts, or None."""
    @property
    def nested_docker(self) -> bool:
        """Whether it asks for a Docker daemon in the guest."""
    @property
    def mounts(self) -> tuple[Mount, ...]:
        """The persistent volumes."""
    @property
    def idle_seconds(self) -> int | None:
        """How long the sandbox can be idle, or None."""
    @property
    def suspend_on_idle(self) -> _Continuity | None:
        """What to keep of an idle sandbox, "files" or "memory", or None to end it."""
    @property
    def reuse_setup(self) -> bool:
        """Whether a prepared environment can replace a fresh setup."""
    @property
    def extensions(self) -> dict[str, str]:
        """The requirements that have an owner, by name."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class SandboxRoot:
    """Name one sandbox. Its CID is the sandbox ID.

    Without a nonce, a random one makes a new sandbox. Keep the record and
    use it again to retry.
    """
    def __new__(cls, environment: Cid, *, task: Cid | None = None, nonce: bytes | None = None) -> Self: ...
    def cid(self) -> Cid:
        """The CID of this record's canonical encoding."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate a complete DRISL map. Unknown fields are errors."""
    @property
    def environment(self) -> Cid:
        """The environment the sandbox starts from."""
    @property
    def task(self) -> Cid | None:
        """The task that controls the sandbox, or None."""
    @property
    def nonce(self) -> bytes:
        """The 16 bytes that tell sandboxes of one environment apart."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

class RefConflictError(Error):
    """The name was not in the state that the write expects. Nothing changed.

    current is the Head that the write found, or None if the name had none.
    """
    current: Head | None

@final
class Head:
    """What a name points at, and the version to expect when moving it.

    Heads are equal when their roots and versions are.

    - root is a raw or DRISL CID with a SHA-256 or BLAKE3 digest.
    - version is a short text. Compare it only for equality, and only with
      versions of the same name.
    """
    def __new__(cls, root: Cid, version: str) -> Self: ...
    @property
    def root(self) -> Cid:
        """The current root."""
    @property
    def version(self) -> str:
        """The version that the write of this root gave the name."""
    def __hash__(self) -> int: ...
    def __eq__(self, other: object, /) -> bool: ...

@disjoint_base
class NativeRefs:
    """A store of refs built into Covalence, such as SqliteRefs.

    Calls block and release the GIL. Threads can share a store. A name that is
    empty or over 256 bytes of UTF-8 raises ValueError.
    """
    def get(self, name: str) -> Head | None:
        """Return the head of a name, or None if it was never created or is deleted."""
    def create(self, name: str, root: Cid) -> Head:
        """Point a name at root if it has no head, and return the new head.

        Otherwise raise RefConflictError.
        """
    def compare_and_swap(self, name: str, expected: str, root: Cid) -> Head:
        """Point a name at root if it is at version expected, and return the new head.

        Otherwise raise RefConflictError. The version changes even if the root
        does not.
        """
    def delete(self, name: str, expected: str) -> None:
        """Remove the head of a name if it is at version expected.

        Otherwise raise RefConflictError.
        """
    def list(self, prefix: str = "", *, after: str = "", limit: int = 1000) -> builtins.list[tuple[str, Head]]:
        """Return the first heads under a prefix, in byte order of their names.

        Pass the last name as after to continue. Fewer heads than limit means
        that there are no more. Pages are not a snapshot of concurrent writes.
        """

@final
class MemoryRefs(NativeRefs):
    """Keep refs in memory, until this is dropped.

    >>> from covalence import Cid
    >>> from covalence.refs import MemoryRefs
    >>> refs = MemoryRefs()
    >>> head = refs.create('main', Cid.of(b'one'))
    >>> refs.get('main') == head
    True
    """
    def __new__(cls) -> Self: ...

@final
class SqliteRefs(NativeRefs):
    """Keep refs in a SQLite file, which threads and processes can share.

    A write that returned survives a power failure. The file can also hold the
    blocks of Cas.sqlite. A ref then never survives a power failure without the
    blocks stored before it. Open the block store first, since it chooses the
    layout of a new file.

    Do not put the file on a network filesystem. A call that waits more than
    five seconds for another writer raises StoreError.
    """
    def __new__(cls, path: str | PathLike[str]) -> Self: ...

@final
class S3Refs(NativeRefs):
    """Keep refs in an S3 bucket, one small object each.

    location, prefix, region and profile are those of Kv.s3. Give the store a
    prefix that nothing else writes to. The bucket needs conditional writes, as
    Amazon S3 has. Directory buckets do not work.

    A deleted ref keeps its object, so that no version is used twice. Do not
    remove these objects while anyone can hold a version of the ref. list sends
    one request for each ref, also for deleted ones.
    """
    def __new__(cls, location: str, prefix: str | None = None, *, region: str | None = None, profile: str | None = None) -> Self: ...

class UnsupportedRecipeError(Error):
    """The recipe asks for things that this builder does not have.

    requirements names each one. Nothing was built.
    """
    requirements: frozenset[str]

class BuildFailedError(Error):
    """The recipe did not build: it cannot be parsed, or one of its commands failed.

    log has the end of the builder's log. It can repeat whatever the commands
    printed, so show it only to those who may see the recipe.
    """
    log: str

class BuilderUnavailableError(Error):
    """The builder or a store failed. The build may have finished. Repeat the call."""

def pin_image(image: str, *, insecure: bool = False) -> str:
    """Return the name of the image that a tag has now, which can never change.

    "alpine:3.22" gives "docker.io/library/alpine@sha256:...". A name with a
    digest is checked and given back in this form.

    Credentials come from this user's Docker configuration. Set insecure for
    plain HTTP to a registry on this host.
    """

def store_recipe(
    store: _CasClient,
    dockerfile: str,
    context: str | PathLike[str],
    *,
    buildkit_version: str,
    frontend: str,
    platform: str,
    bases: Sequence[str] = ...,
    build_args: Mapping[str, str] | None = None,
    secret_ids: Sequence[str] = ...,
    source_date_epoch: int = 0,
    ignore: str | PathLike[str] | None = None,
    insecure: bool = False,
) -> Cid:
    """Store everything that an image is built from, and return its CID.

    The CID is the key of the build. Two checkouts of the same files give the
    same one. The recipe is public to whoever can read the store.

    - dockerfile is the text of the Dockerfile.
    - context is a directory, without what its ignore file excludes. The ignore
      file is .dockerignore in the directory, or the one at the path ignore.
      Exclude .git, which differs between clones.
    - buildkit_version and frontend pin the builder: a version such as
      "v0.35.2", and the digest of a docker/dockerfile image.
    - platform is the target, such as "linux/amd64".
    - bases has the name of each image that a FROM uses, exactly as it is
      written there. Every one needs a digest, as pin_image returns. Their
      manifests are read from their registries.
    - secret_ids names the secrets that commands mount. Never put the value of a
      secret in the Dockerfile, the context or build_args.
    - source_date_epoch, in Unix seconds, is the latest time that a file which
      the build writes can have.

    A recipe that is not allowed raises ValueError.
    """

@final
class Build:
    """Record the image that a builder made from a recipe.

    Pass image to SandboxSpec, or use cid() as the image of an Environment.
    """
    def __new__(cls, recipe: Cid, image: str, *, size: int, media_type: str = "application/vnd.oci.image.manifest.v1+json") -> Self: ...
    def cid(self) -> Cid:
        """The CID of this record's canonical encoding."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate a complete DRISL map. Unknown fields are errors."""
    @property
    def recipe(self) -> Cid:
        """The recipe that was built."""
    @property
    def image(self) -> str:
        """The image as registry/name@digest, which can never change."""
    @property
    def media_type(self) -> str:
        """The media type of the image's manifest or index."""
    @property
    def size(self) -> int:
        """The size of the image's manifest or index in bytes."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class BuildKit:
    """Build with a BuildKit daemon, and push to one repository.

    It runs the buildctl command, which finds registry credentials in this
    user's Docker configuration. The daemon pushes the image itself.

    - address is one that buildctl --addr takes, such as
      "docker-container://name" or "tcp://builder.example:1234".
    - repository is where images go, such as "ghcr.io/acme/app".
    - A build can run for at most timeout seconds.
    - tls is an absolute directory with ca.pem, cert.pem and key.pem. Use it for
      every daemon on a network.
    - secrets maps the IDs that a recipe can mount to their values.
    - program is the absolute path of buildctl, if it is not on the PATH.
    - frontend is a repository to pull the Dockerfile frontend from instead of
      docker/dockerfile.
    - Set insecure for plain HTTP to a registry on this host.

    Calls block and release the GIL. Threads can share a builder.
    """
    def __new__(
        cls,
        address: str,
        repository: str,
        *,
        timeout: float,
        tls: str | PathLike[str] | None = None,
        secrets: Mapping[str, str] | None = None,
        program: str | PathLike[str] | None = None,
        frontend: str | None = None,
        insecure: bool = False,
    ) -> Self: ...
    def build(self, store: _CasClient, recipe: Cid) -> Build:
        """Build a stored recipe, push the image and say where it is.

        store is any CasClient with the recipe and its context. Repeating the
        call is safe. Use Builds to build each recipe once.
        """
    def arguments(self, store: _CasClient, recipe: Cid) -> list[str]:
        """Return the arguments that build gives buildctl, without building.

        Paths are relative to a scratch directory. No argument has the value of
        a secret.
        """

_StringFormat: TypeAlias = Literal["at-uri", "datetime", "did", "nsid", "record-key", "space-ref", "tid"]

class RepoConflictError(Error):
    """A record or the repository was not in the state that the write expects. Nothing changed.

    collection and rkey name the record, or are None if the repository was at another
    commit. current is the Cid that the write found there, or None if there was none.
    """
    collection: str | None
    rkey: str | None
    current: Cid | None

def check_format(format: _StringFormat, text: str) -> str:
    """Return text if it has a Lexicon string format, else raise ValueError.

    format is one of "at-uri", "datetime", "did", "nsid", "record-key",
    "space-ref" or "tid". An "at-uri" can also be one of the at:space/ names of
    permissioned data. In a Pydantic model, bind the format with
    functools.partial and use the result as an AfterValidator.

    >>> from covalence.repo import check_format
    >>> check_format('nsid', 'com.example.note')
    'com.example.note'
    """

def next_tid(after: str | None = None) -> str:
    """Return a new TID from the clock, which sorts after another TID.

    A TID is a 13-character timestamp, usual as a record key or a revision. If
    the clock is behind after, the result is one microsecond later than after.

    >>> from covalence.repo import next_tid
    >>> first = next_tid()
    >>> next_tid(first) > first
    True
    """

def record_element(collection: str, rkey: str, cid: Cid) -> str:
    """Return the collection/rkey/cid element used in a repository set hash."""

@final
class LtHash:
    """A digest of a set of strings that can add or remove one without the others.

    This is the set hash of AT Protocol permissioned data, with the same states
    and digests. A hash never changes: add and remove return a new one.

    - state is the 2048 bytes of an earlier hash, or None for the empty set.
    - Hashes are equal when their states are, whatever the order of changes.
    - Adding a string twice differs from adding it once. Removing one that was
      never added is not detected.

    >>> from covalence.repo import LtHash
    >>> LtHash().add('a').add('b').remove('a') == LtHash().add('b')
    True
    """
    def __new__(cls, state: bytes | None = None) -> Self: ...
    @staticmethod
    def from_records(
        records: Iterable[tuple[str, str, Cid | None]], *, expected_digest: bytes | None = None,
    ) -> LtHash:
        """Rebuild a repository hash from (collection, rkey, cid) triples in any order.

        A None cid marks a tombstone and contributes no element.
        Invalid names, invalid links and repeated paths raise ValueError.
        If supplied, the 32-byte expected_digest must match or IntegrityError
        is raised. This checks the links without fetching record bodies.
        """
    def apply(self, ops: Sequence[RepoOp]) -> LtHash:
        """Return the hash after applying all operations without checking prior membership."""
    def add(self, element: str) -> Self:
        """Return the hash of this set with one more element."""
    def remove(self, element: str) -> Self:
        """Return the hash of this set without an element that was added."""
    @property
    def state(self) -> bytes:
        """The 2048 bytes to store, from which a new LtHash resumes."""
    @property
    def digest(self) -> bytes:
        """The SHA-256 of the state: the data of an AT Protocol space commit."""
    def __eq__(self, other: object, /) -> bool: ...
    __hash__: ClassVar[None]  # type: ignore[assignment]

@final
class Write:
    """A change to make to one record with Repo.apply.

    Make one with create, put or delete. value is anything that Value takes: a
    dict whose "$type" is the collection, of at most 1 MiB when encoded.
    """
    @staticmethod
    def create(collection: str, rkey: str, value: _NativeInput[_Item]) -> Write:
        """Store a record where there is none."""
    @staticmethod
    def put(collection: str, rkey: str, value: _NativeInput[_Item], *, swap: Cid | None = None) -> Write:
        """Store a record, or replace the one that is there.

        With swap, the record must be there with that Cid.
        """
    @staticmethod
    def delete(collection: str, rkey: str, *, swap: Cid | None = None) -> Write:
        """Delete a record, if there is one.

        With swap, the record must be there with that Cid.
        """

@final
class RepoOp:
    """A change to one record between two states of a repository.

    It has the fields of an AT Protocol space repoOp. The new content is not
    included, only its Cid.
    """
    def __new__(
        cls, collection: str, rkey: str, *, cid: Cid | None = None, prev: Cid | None = None,
    ) -> Self: ...
    def apply_to(self, state: LtHash) -> LtHash:
        """Return a new hash with prev removed and cid added, without checking membership."""
    @property
    def collection(self) -> str:
        """The record's collection."""
    @property
    def rkey(self) -> str:
        """The record's key in the collection."""
    @property
    def cid(self) -> Cid | None:
        """The record's Cid after the change, or None if it was deleted."""
    @property
    def prev(self) -> Cid | None:
        """The record's Cid before the change, or None if it was created."""
    def __eq__(self, other: object, /) -> bool: ...
    __hash__: ClassVar[None]  # type: ignore[assignment]

@final
class Snapshot:
    """The records of a repository at one commit. It never changes.

    Reads check each block against its Cid. A block that is missing, such as
    one that was erased, raises StoreError.

    ProllyMap(cas, snapshot.records) reads the same records one at a time. Its
    keys are the UTF-8 text of collection/rkey, and its values are links.
    """
    @staticmethod
    def open(cas: Cas, cid: Cid) -> Snapshot:
        """Read the commit named by a Cid."""
    @property
    def cid(self) -> Cid:
        """The commit's Cid, which names this state and all its records."""
    @property
    def space(self) -> str:
        """The space the records are in."""
    @property
    def repo(self) -> str:
        """The DID whose repository this is."""
    @property
    def rev(self) -> str:
        """The TID of this state, which sorts after those of earlier commits."""
    @property
    def state(self) -> LtHash:
        """The hash of the set of collection/rkey/cid of every record."""
    @property
    def records(self) -> Cid:
        """The root of the ProllyMap of the records."""
    def get(self, collection: str, rkey: str) -> Cid | None:
        """Return the Cid of a record, or None if there is none."""
    def read(self, collection: str, rkey: str) -> Value | None:
        """Return the content of a record, or None if there is none."""
    def list(self, collection: str | None = None) -> builtins.list[tuple[str, str, Cid]]:
        """Return the collection, key and Cid of every record, in byte order.

        With collection, return only the records in it.
        """
    def ops_since(self, older: Snapshot) -> builtins.list[RepoOp]:
        """Return what changed from an older state to this one, in byte order.

        This reads only the parts that differ. A record that changed and changed
        back is not included. A state of another repository raises
        IntegrityError.
        """
    def verify(self) -> None:
        """Check the whole record map, and that state is the hash of its records.

        Otherwise raise IntegrityError. This does not read the records.
        """

@final
class Repo:
    """One author's records in a space: a named, mutable set of small documents.

    - cas holds the blocks. refs holds the current commit under name. Give each
      repository a name of its own, of at most 256 bytes of UTF-8.
    - space is the at:space/ name of the space, and repo the author's DID.
    - Making a Repo reads nothing. The repository exists from its first write.

    Calls block and release the GIL. Threads can share a Repo. After StoreError
    a write may have been applied. Read head again before you decide what to do.

    >>> from covalence import Cas
    >>> from covalence.refs import MemoryRefs
    >>> from covalence.repo import Repo, Write
    >>> repo = Repo(Cas.memory(), MemoryRefs(), 'amy', repo='did:plc:amy',
    ...     space='at:space/did:plc:org/com.example.group/default')
    >>> note = {'$type': 'com.example.note', 'text': 'hello'}
    >>> state, ops = repo.apply([Write.create('com.example.note', '1', note)])
    >>> state.read('com.example.note', '1').to_native() == note
    True
    """
    def __new__(cls, cas: Cas, refs: NativeRefs, name: str, *, space: str, repo: str) -> Self: ...
    def head(self) -> Snapshot | None:
        """Return the current state, or None before the first write.

        If name is another repository's, raise IntegrityError.
        """
    def apply(self, writes: Sequence[Write], *, swap_commit: Cid | None = None) -> tuple[Snapshot, list[RepoOp]]:
        """Make all writes in one commit, or none of them.

        Return the new state, and what this call changed. If the records already
        were as written, there are no changes and no new commit.

        - A write that does not find what it expects raises RepoConflictError.
          So does the call if swap_commit is given and is not the current commit.
        - Writers of different records do not conflict. A call that another
          writer overtakes checks its writes again and retries. After 16 lost
          races it raises covalence.refs.RefConflictError and changes nothing.
        - An invalid record, or two writes to one record, raises ValueError.
        """

class SandboxRefusedError(Error):
    """The provider will never do this, such as launch a sandbox as described.

    reason has the provider's words. They can repeat the spec, so do not log them.
    """
    reason: str

class UnsupportedOptionsError(SandboxRefusedError):
    """The spec uses options that this provider does not have.

    options names each one. Nothing was started.
    """
    options: frozenset[str]

class SandboxUnavailableError(Error):
    """The outcome of the call is unknown. Repeat it with the same name."""

def sandbox_name(prefix: str, cid: Cid) -> str:
    """Return the name of the one sandbox of a record, as prefix-cid.

    The same record always gives the same name, so a repeated launch finds the
    first sandbox. The prefix has at most three lowercase letters or digits.
    """

@final
class ProviderCapabilities:
    """Say what a provider can do beyond the calls that every one has.

    - options names the launch options it can enforce.
    - suspend is what survives a suspend: "files", or "memory" with every
      process too. None means that it cannot suspend a sandbox.
    """
    def __new__(cls, options: Set[str], *, suspend: _Continuity | None = None) -> Self: ...
    @property
    def options(self) -> frozenset[str]:
        """The launch options it can enforce."""
    @property
    def suspend(self) -> _Continuity | None:
        """What survives a suspend, or None if it cannot suspend a sandbox."""
    def missing(self, spec: SandboxSpec) -> frozenset[str]:
        """Return the options the spec uses that are missing here.

        "suspend_on_idle" is missing too if less than it asks for would survive.
        """
    def __eq__(self, other: object, /) -> bool: ...

@final
class Status:
    """Report on one sandbox.

    - health is "starting", "up", "suspending", "suspended", "ended" or
      "missing". Only a sandbox that is "up" accepts work.
    - endpoints has the URL that reaches each exposed port. It is empty unless
      the sandbox is up, and can change after it was suspended.
    """
    def __new__(cls, health: _Health, *, endpoints: Mapping[int, str] | None = None) -> Self: ...
    @property
    def health(self) -> _Health:
        """Whether the sandbox runs."""
    @property
    def endpoints(self) -> dict[int, str]:
        """The URL of each exposed port."""
    def __eq__(self, other: object, /) -> bool: ...

@final
class SandboxSpec:
    """Hold everything a provider needs to start a sandbox and its main process.

    It is not a record: secret_env holds secrets, so never store or log it.

    - image is a reference the provider can resolve. Pin a digest.
    - command runs without a shell, in cwd or else the image's directory.
    - The provider ends the sandbox lifetime_seconds after it starts, whatever
      it is doing. Setup and time asleep count. With None, it runs until its
      main process ends or it is stopped.
    - The provider gives up unless the sandbox is up startup_seconds after the
      launch, including any wait for capacity. The launch is then refused, or
      the sandbox has ended if the launch had already returned.
    - env, command and labels are never secret. A provider may keep them in
      templates and snapshots that other sandboxes start from.
    - secret_env has variables that only this sandbox can ever hold. A provider
      that would keep them in anything shared refuses.
    - secrets maps variables to the names of secrets that the provider holds.
    - identity_url is where the sandbox proves who it is, for example to collect
      its secrets while it runs. The provider sets the Authorization header of
      its requests to that host to a short-lived token that it signs and that
      names the sandbox. The sandbox never holds the token. The service must
      check it. The policy must let the sandbox reach the host.
    - ports are the TCP ports to expose. Status.endpoints has their URLs.
    - labels are for the operator's own tools.
    - caches names saved environments to start from, best first, if the
      policy allows reuse_setup.
    - startup stages files and runs a setup command before the main process.

    Every provider enforces the CPU and memory limits and env.
    options names everything else that the spec asks for.
    """
    def __new__(
        cls,
        image: str,
        command: Sequence[str],
        *,
        policy: Policy,
        lifetime_seconds: int | None,
        startup_seconds: int | None = None,
        cwd: str | None = None,
        env: Mapping[str, str] | None = None,
        secret_env: Mapping[str, str] | None = None,
        secrets: Mapping[str, str] | None = None,
        identity_url: str | None = None,
        ports: Sequence[int] | None = None,
        labels: Mapping[str, str] | None = None,
        caches: Sequence[str] = ...,
        startup: Startup | None = None,
    ) -> Self: ...
    @property
    def options(self) -> frozenset[str]:
        """The options that the spec uses, by the name of the field that asks for
        each, such as "gpu" or "deny_egress".
        """
    def check(self, capabilities: ProviderCapabilities) -> None:
        """Raise UnsupportedOptionsError if capabilities is missing an option.

        Call this first when you write a provider, so that an option is refused
        rather than ignored.
        """
    @property
    def image(self) -> str:
        """The image reference."""
    @property
    def command(self) -> tuple[str, ...]:
        """The main program and its arguments."""
    @property
    def cwd(self) -> str | None:
        """The directory of the main process, or None for the image's."""
    @property
    def env(self) -> dict[str, str]:
        """The variables of the main process that are not secret."""
    @property
    def secret_env(self) -> dict[str, str]:
        """The variables that only this sandbox can hold."""
    @property
    def secrets(self) -> dict[str, str]:
        """The names of the secrets to set variables to, by variable."""
    @property
    def identity_url(self) -> str | None:
        """Where the sandbox proves who it is, or None."""
    @property
    def policy(self) -> Policy:
        """The resources and network access."""
    @property
    def lifetime_seconds(self) -> int | None:
        """How long the sandbox can run, or None for until it is stopped."""
    @property
    def startup_seconds(self) -> int | None:
        """How long the sandbox can take to be up, or None for no limit."""
    @property
    def ports(self) -> tuple[int, ...]:
        """The TCP ports to expose, in order."""
    @property
    def labels(self) -> dict[str, str]:
        """The labels for the operator's own tools."""
    @property
    def caches(self) -> tuple[str, ...]:
        """The saved environments to start from, best first."""
    @property
    def startup(self) -> Startup | None:
        """The startup plan, or None."""
    def __eq__(self, other: object, /) -> bool: ...

@disjoint_base
class NativeProvider:
    """A sandbox provider built into Covalence, such as Gateway or Docker.

    Calls block and release the GIL. Threads can share a provider.
    """
    def capabilities(self) -> ProviderCapabilities:
        """Return what this provider can do."""
    def launch(self, name: str, spec: SandboxSpec) -> Status:
        """Start a sandbox, unless one of this name exists, and report on it.

        An existing one is returned as it is, whatever the spec says, even if it
        is suspended. This can return while the sandbox is starting. Only
        SandboxRefusedError is final. After SandboxUnavailableError, repeat the
        call with the same name.
        """
    def status(self, name: str) -> Status:
        """Report on the sandbox of this name without waking it."""
    def stop(self, name: str) -> None:
        """End and remove the sandbox of this name. Absence is success."""
    def suspend(self, name: str) -> Status:
        """Ask for a sandbox that is up to be suspended, and report on it.

        This can return while state is being saved. A sandbox that is not up is
        returned as it is. Raise SandboxRefusedError if capabilities().suspend is
        None.
        """
    def resume(self, name: str) -> Status:
        """Ask for a suspended sandbox to continue, and report on it.

        The same rules hold as for suspend.
        """

@final
class Gateway(NativeProvider):
    """Run sandboxes through an HTTP sandbox gateway.

    The url needs HTTPS, except on a loopback IP address. Each call is one
    request that takes at most timeout seconds.

    - options names what the service enforces: by default "caches", "disk_gib",
      "gpu", "internet" and "lifetime_seconds". It can have any option but
      "startup". A spec that uses another raises UnsupportedOptionsError before
      any request.
    - suspend says what the service keeps of a suspended sandbox, "files" or
      "memory". By default it cannot suspend one.
    """
    def __new__(cls, url: str, token: str, *, options: Set[str] | None = None, suspend: _Continuity | None = None, timeout: float = 30.0) -> Self: ...

@final
class Docker(NativeProvider):
    """Run sandboxes as containers of the local Docker daemon.

    It uses the docker command and local images, and never pulls one. Every
    container can have labels, a cwd, secret_env, no network, any lifetime and a
    startup limit. A suspend keeps its files and ends its processes. Grant more here:

    - network is a Docker network, such as "bridge". It allows internet access
      and ports, which are published on 127.0.0.1.
    - volumes maps the names that a policy can mount to named Docker volumes.
    - secrets maps the names that a spec can use to their values.
    - cap_add lists Linux capabilities for root in every container, which has none
      by default. An entrypoint that changes user needs ["SETUID", "SETGID"], and
      "KILL" to get SIGTERM on suspend. Only those Docker gives by default are valid.
    - store is any CasClient. It allows startup plans, whose inputs it holds. A
      setup command can run for at most setup_timeout seconds.

    Use one Docker for each daemon. A container ends at its deadline, but its
    processes could prevent that. Call remove_expired regularly.
    """
    def __new__(
        cls,
        *,
        network: str | None = None,
        volumes: Mapping[str, str] | None = None,
        secrets: Mapping[str, str] | None = None,
        cap_add: Sequence[str] = ...,
        store: _CasClient | None = None,
        setup_timeout: float = 600.0,
    ) -> Self: ...
    def remove_expired(self) -> list[str]:
        """Remove the sandboxes whose lifetime has ended and return their names."""

@final
class Harness:
    """Link a program that does a task's work and its public configuration.

    Never link a secret. Anyone who can read the task can read these.
    """
    def __new__(cls, package: Cid, config: Cid) -> Self: ...
    def cid(self) -> Cid:
        """The CID of this record's canonical encoding."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate a complete DRISL map. Unknown fields are errors."""
    @property
    def package(self) -> Cid:
        """The program's files."""
    @property
    def config(self) -> Cid:
        """The program's public configuration."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class TaskSpec:
    """Describe a task's inputs. Any number of tasks can share one spec."""
    def __new__(cls, environment: Cid, harness: Cid, attachments: Mapping[str, Cid] | None = None) -> Self: ...
    def cid(self) -> Cid:
        """The CID of this record's canonical encoding."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate a complete DRISL map. Unknown fields are errors."""
    @property
    def environment(self) -> Cid:
        """The environment of the task's sandbox."""
    @property
    def harness(self) -> Cid:
        """The program that does the work."""
    @property
    def attachments(self) -> Mapping[str, Cid]:
        """The attached items by relative path."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class TaskRoot:
    """Name one run of a spec. Its CID is the task ID.

    Without a nonce, a random one makes a new run. Keep the record and use
    it again to retry.
    """
    def __new__(cls, spec: Cid, *, nonce: bytes | None = None) -> Self: ...
    def cid(self) -> Cid:
        """The CID of this record's canonical encoding."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate a complete DRISL map. Unknown fields are errors."""
    def sandbox(self, environment: Cid) -> SandboxRoot:
        """Return the root of the task's own sandbox.

        Pass the environment that the task's spec links.
        """
    @property
    def spec(self) -> Cid:
        """The task's spec."""
    @property
    def nonce(self) -> bytes:
        """The 16 bytes that tell runs of one spec apart."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Item:
    """Link data to the schema that says how to read it."""
    def __new__(cls, schema: Cid, data: Cid) -> Self: ...
    def cid(self) -> Cid:
        """The CID of this record's canonical encoding."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate a complete DRISL map. Unknown fields are errors."""
    @property
    def schema(self) -> Cid:
        """The schema of the data."""
    @property
    def data(self) -> Cid:
        """The data."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Event:
    """Record one change to a sandbox or task.

    Fields that the kind of event does not have are None.
    """
    def cid(self) -> Cid:
        """The CID of this record's canonical encoding."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate a complete DRISL map. Unknown fields are errors."""
    @staticmethod
    def requested(root: Cid, state: _Goal, *, reason: _Reason | None = None, expires_at: datetime | None = None, epoch: int = 0) -> Event:
        """Ask for "ready", "suspended" or "closed".

        Closing requires a reason.
        The initial request needs a timezone-aware deadline.
        Increment epoch on each wake.
        """
    @staticmethod
    def settled(state: _Goal, *, epoch: int = 0) -> Event:
        """Report that the provider reached a requested state."""
    @staticmethod
    def began(turn: int, input: Cid) -> Event:
        """Begin the next numbered turn with its input."""
    @staticmethod
    def finished(turn: int, output: Cid | None = None) -> Event:
        """Finish a running turn with an optional answer."""
    @staticmethod
    def renewed(expires_at: datetime) -> Event:
        """Record a confirmed lease extension."""
    @staticmethod
    def linked(item: Cid) -> Event:
        """Report an attached item."""
    @property
    def kind(self) -> Literal["requested", "settled", "linked", "began", "finished", "renewed"]:
        """The kind of lifecycle change."""
    @property
    def root(self) -> Cid | None:
        """The sandbox or task of a request."""
    @property
    def state(self) -> _Goal | None:
        """The state requested or settled."""
    @property
    def reason(self) -> _Reason | None:
        """Why a request closes."""
    @property
    def expires_at(self) -> datetime | None:
        """The requested or renewed deadline in UTC."""
    @property
    def item(self) -> Cid | None:
        """The attached item."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Lifecycle:
    """Compute the state of one sandbox or task from its events in order.

    One request is pending at a time. Closing overtakes a pending request and
    takes effect at once. Closed is final.
    """
    def __new__(cls, root: Cid) -> Self: ...
    def admit(self, state: _Goal) -> bool:
        """Return whether a request for a state is new, or repeats the last one.

        Append nothing for a repeat. Raise ConflictError if it is not allowed.
        """
    def apply(self, event: Event) -> None:
        """Apply the next event.

        Raise ConflictError and change nothing if the state does not allow it.
        When a late settled event is refused, release what it allocated.
        """
    @property
    def root(self) -> Cid:
        """The sandbox or task."""
    @property
    def state(self) -> _State | None:
        """The current state, or None before the first request."""
    @property
    def turns(self) -> int:
        """Number of turns started."""
    @property
    def epoch(self) -> int:
        """Number of wakes requested."""
    @property
    def active(self) -> int | None:
        """The running turn, or None."""
    @property
    def requested(self) -> _Goal | None:
        """The last state asked for, or None before the first request."""
    @property
    def is_settled(self) -> bool:
        """Whether the provider confirmed the last request."""
    @property
    def reason(self) -> _Reason | None:
        """Why it closed, or None."""
    @property
    def expires_at(self) -> datetime | None:
        """When it expires, in UTC, or None before the first request."""
    @property
    def items(self) -> tuple[Cid, ...]:
        """The attached items, in order and without repeats."""

@final
class TaskHistory:
    """Open a pinned task event index or start an empty one."""
    def __new__(cls, cas: Cas, root: Cid, head: Cid | None = None) -> Self: ...
    @property
    def head(self) -> Cid:
        """The index root, readable by covalence.events.EventIndex."""
    @property
    def lifecycle(self) -> Lifecycle:
        """An independent copy of the lifecycle at this head."""
    def append(self, event: Event) -> Cid:
        """Store a change and return the new index root."""

@final
class View:
    """Read and write what a client sees of a sandbox or task, as JSON over HTTP.

    Services are (name, transports) pairs. A transport is "wt" for
    WebTransport, "ws" for WebSocket or another name that the host uses.
    Links are CID text in the JSON.
    """
    def __new__(cls, id: Cid, state: _State, *, expires_at: datetime, can_suspend: bool, services: Sequence[tuple[str, Sequence[str]]], head: Cid, position: int) -> Self: ...
    @staticmethod
    def from_json(text: str) -> View:
        """Parse JSON. Unknown and missing fields raise ValueError."""
    def to_json(self) -> str:
        """The JSON text."""
    @property
    def id(self) -> Cid:
        """The sandbox or task."""
    @property
    def state(self) -> _State:
        """The current state."""
    @property
    def expires_at(self) -> datetime:
        """When it expires, in UTC."""
    @property
    def can_suspend(self) -> bool:
        """Whether it can be suspended."""
    @property
    def services(self) -> list[tuple[str, list[str]]]:
        """The services it offers, with the transports each accepts."""
    @property
    def head(self) -> Cid:
        """The latest stored event."""
    @property
    def position(self) -> int:
        """The place of that event in the log."""
    def __eq__(self, other: object, /) -> bool: ...

@final
class ResolvedTask:
    """A task with every record its specification links, read before it starts."""
    @staticmethod
    def load(cas: Cas, task: Cid) -> ResolvedTask:
        """Read a task and check each record against its link and schema.

        The image, the harness content, and the schema and data of each item
        only need to exist. A missing block raises StoreError. A corrupt block
        or a link to another kind of record raises IntegrityError.
        """
    @property
    def root(self) -> TaskRoot:
        """The task's root."""
    @property
    def sandbox(self) -> SandboxRoot:
        """The root of the task's sandbox."""
    @property
    def spec(self) -> TaskSpec:
        """The task's spec."""
    @property
    def harness(self) -> Harness:
        """The spec's harness."""
    @property
    def environment(self) -> Environment:
        """The spec's environment."""
    @property
    def startup(self) -> Startup:
        """The environment's startup plan."""
    @property
    def policy(self) -> Policy:
        """The environment's policy."""

@final
class ProllyMap:
    """A Prolly map of ordered byte keys and DASL values on a Cas.

    Omit root to store an empty map. Opening a DRISL BLAKE3 root does no I/O.
    Successful edits advance this handle. Earlier roots and iterators keep
    their original entries. Missing nodes raise StoreError and invalid nodes
    raise IntegrityError, including during iteration.
    """
    def __new__(cls, cas: Cas, root: Cid | None = None) -> Self: ...
    @property
    def root(self) -> Cid:
        """The CID of the current map root."""
    def put(self, key: bytes, value: Value) -> Cid:
        """Insert or replace a value and return the resulting root CID."""
    def delete(self, key: bytes) -> Cid:
        """Remove a key if present and return the resulting root CID."""
    def apply(self, edits: Sequence[tuple[bytes, Value | None]]) -> Cid:
        """Apply (key, value) edits and return the resulting root CID.

        Keys must strictly increase or ValueError is raised. None removes a
        key. Value(None) stores null. A failed batch leaves root unchanged.
        """
    def get(self, key: bytes) -> Value | None:
        """Return the value at key, or None if absent."""
    def range(self, start: bytes | None = None, end: bytes | None = None) -> Iterator[tuple[bytes, Value]]:
        """Yield (key, value) in byte order from start inclusive to end exclusive.

        Omit either bound to leave that side open.
        """
    def prefix(self, prefix: bytes) -> Iterator[tuple[bytes, Value]]:
        """Yield (key, value) in byte order for keys beginning with prefix."""
    def diff(self, old_root: Cid, new_root: Cid | None = None) -> Iterator[tuple[bytes, Value | None, Value | None]]:
        """Yield changed (key, old, new) triples in byte order on this store.

        new_root defaults to the current root. None marks absence on either
        side. Equal subtrees are skipped without reading their blocks.
        """
    def verify(self) -> None:
        """Reread every map node and check its CID and canonical tree structure.

        Links inside values are preserved. Use covalence.cas.walk_blocks to
        also check the blocks they name.
        """

@final
class Vfs:
    """An immutable filesystem tree in a Cas, using the candidate filesystem profile.

    Paths are slash-separated bytes relative to the root. Use b"" for the root.
    Entry values contain [0, cid, size] for a file, [1, cid, size] for an
    executable, [2, target_bytes] for a symbolic link, or [3, cid] for a directory.
    """
    def __new__(cls, cas: Cas, root: Cid) -> Self: ...
    @staticmethod
    def import_dir(cas: Cas, directory: str | PathLike[str]) -> Vfs:
        """Import a stable local directory into the store on Unix.

        Preserves raw names, empty directories, symbolic link targets and the
        owner execute bit on regular files. Special files raise UnsupportedError.
        """
    @property
    def root(self) -> Cid:
        """The CID of the root directory."""
    def lookup(self, path: bytes) -> Value | None:
        """Return the entry at path, or None when a name is absent."""
    def read(self, path: bytes) -> bytes:
        """Read a whole regular or executable file without following symbolic links."""
    def list(self, path: bytes, *, after: bytes | None = None, limit: int = 256) -> builtins.list[tuple[bytes, Value]]:
        """List up to limit (name, entry) pairs in byte order, starting after the given name."""
    def diff(self, other: Vfs) -> builtins.list[tuple[bytes, Value | None]]:
        """Return ordered (path, new_entry) edits from this tree to other.

        A removed path has new_entry None. A directory added or removed as a
        whole contributes one edit.
        """

@final
class LeanGraphDatabase:
    """An opened lean-graph database and its loaded graph."""

    def __new__(cls, path: Path) -> Self:
        """Opens a database written by `lean-graph extract` and loads its graph."""

    @property
    def path(self) -> Path:
        """The path of the opened graph database."""

    def meta(self) -> list[tuple[str, str]]:
        """Provenance: project, commit, toolchain, … (the `meta` table)."""

    def counts(self) -> tuple[int, int, int, int]:
        """Counts: declarations (scanned), all nodes, edges, modules."""

    def view(self, toml: str | None=None, file: Path | None=None, set: list[str] | dict[str, bool | str | list[str] | tuple[str, ...]]=...) -> LeanGraphView:
        """Apply a filter file, TOML text and overrides in that order.

        Pass a dictionary of filter fields or a list of `KEY=VALUE` lines.
        """

    def analyze(self, view: LeanGraphView, analyses: list[str]=..., roots: list[str]=..., params: str | None=None, trust: list[str]=..., trust_profile: Path | None=None, top: int=15) -> str:
        """Runs analyses on a view; returns JSON `{analysis: {metrics,
decl_scores, module_scores, groups, notes}}`."""

    def store(self, scope: str, analysis: str, output: str, params: str | None=None, filter: str | None=None) -> int:
        """Stores an analysis output (JSON as `covalence.LeanGraphDatabase.analyze` returns
per analysis) under a scope; returns the run id. The viewer shows the
scores under "Top" and the metrics under "Metrics"."""

    def cone(self, roots: list[str], mode: str='statement', subjects: list[str]=..., trust: list[str]=..., trust_profile: Path | None=None, reverse: bool=False) -> list[str]:
        """The cone of some declarations (keys) on the raw graph."""

    def path_between(self, view: LeanGraphView, a: str, b: str) -> list[str] | None:
        """A shortest dependency path between two declarations in a view."""

    def decl(self, key: str) -> str:
        """One declaration's record, as JSON."""

    @staticmethod
    def analyses() -> list[tuple[str, str, bool]]:
        """The names of the analyses, with their descriptions."""

@final
class LeanGraphView:
    """A filtered, folded view: its nodes and edges, materialised."""

    def __len__(self) -> int:
        """Return the number of declarations in this view."""

    def edge_count(self) -> int:
        """The number of (deduplicated) edges."""

    def config(self) -> str:
        """The filter configuration, as JSON."""

    def keys(self) -> list[str]:
        """The node keys, in local order."""

    def export(self, format: str) -> str:
        """The view in an export format: `json` (`lean-graph.subgraph.v1`),
`node-link` (NetworkX), `graphml`, `sil-graph`."""

    def node_columns(self) -> dict[str, list[str | None] | tuple[bytes, str]]:
        """Node columns: strings as lists, numbers as `(bytes, dtype)`."""

    def edge_columns(self, *, named: bool=False) -> dict[str, list[str] | list[list[str]] | tuple[bytes, str]]:
        """Return source, target, kinds and weight columns in edge order.

        By default, endpoints are row numbers and kinds are masks over
        `kind_names`. With `named=True`, endpoints are declaration keys
        and each edge has a list of kind names.
        """

def lean_graph_extract(db: Path, facts: Path | None=None, roots: list[str]=..., cache: Path | None=None, only: list[str]=..., force: bool=False) -> str:
    ...

@final
class LeanExport:
    """A structurally validated Lean-NDJSON 3.1.0 export; this does not check proofs."""
    @staticmethod
    def from_ndjson(data: bytes, *, max_bytes: int = 268435456, max_line_bytes: int = 16777216, max_events: int = 4000000) -> LeanExport:
        """Decode NDJSON with byte, line and event budgets."""
    def to_ndjson(self) -> bytes:
        """Return the export as one compact JSON event per line."""
    def to_dag(self) -> tuple[str, dict[str, bytes]]:
        """Return the manifest CID and a dictionary of CID to encoded DRISL blocks."""
    @staticmethod
    def from_dag(root: str, blocks: dict[str, bytes], *, max_bytes: int = 268435456) -> LeanExport:
        """Verify supplied DAG blocks and reconstruct a validated NDJSON export."""
    def dependencies(self, max_visits: int = 20000000) -> str:
        """Return declaration dependency names as JSON, preserving name segments."""
    def axiom_closure_digest(self, name: str) -> str:
        """Compute the declaration-closure CID of an axiom in a trusted export."""
    def check_nanoda(self, executable: Path, digest: str, allowed_axioms: list[tuple[str, str]] | None = None, *, timeout: float = 60.0, threads: int = 1, nat_extension: bool = False, string_extension: bool = False) -> str:
        """Run a pinned nanoda executable with an explicit axiom policy and timeout."""

def lean_olean_facts(module: str, parts: list[Path]) -> str:
    """Decode local-module facts from the explicitly supplied ordered object-file parts."""

_Json: TypeAlias = None | bool | int | float | str | list[_Json] | dict[str, _Json]

def olean_facts(module: str, path: str | Path) -> dict[str, _Json]:
    """Read local-module facts, including sibling server and private parts.

    Use only trusted compiler artifacts. Semantic decoding has no traversal
    budget and supports the tested Lean 4.35.0-rc4 layout.
    """

def put_export(cas: _CasClient, export: LeanExport) -> Cid:
    """Store a linked export's DRISL blocks and return its manifest CID."""

def get_export(cas: _CasClient, root: Cid, *, max_bytes: int = 268435456, max_blocks: int = 4000000) -> LeanExport:
    """Fetch and verify a linked export within byte and block budgets.

    Missing blocks raise KeyError. A store may fetch a whole block before
    the byte limit is checked.
    """

@final
class ChunkedFile:
    """An immutable manifest of raw BLAKE3 blocks in file order.

    Repeated links count each time. Empty files have no links.
    Construction checks the manifest's shape. Read the file to check its bytes.
    """
    TAG: ClassVar[str]
    """Default DRISL tag for files with unspecified block lengths."""
    FIXED_TAG: ClassVar[str]
    """DRISL tag for files with a fixed block size."""
    MAX_BLOCK_SIZE: ClassVar[int]
    """Maximum payload length in bytes of one block."""
    MAX_BLOCKS: ClassVar[int]
    """Maximum number of links in a manifest, including repeats."""
    def __new__(cls, size: int, sha256: bytes, blocks: tuple[Cid, ...]) -> Self: ...
    def with_block_size(self, block_size: int) -> Self:
        """Return a v2 manifest with fixed-size blocks except for the last one.

        Use the block size passed to store. This checks the block count, not
        the bytes. Older readers only accept the default v1 format.
        """
    @property
    def block_size(self) -> int | None:
        """Fixed block size in bytes, or None for v1 manifests."""
    @property
    def size(self) -> int:
        """Total length of the file in bytes."""
    @property
    def sha256(self) -> bytes:
        """The 32-byte SHA-256 digest of the concatenated blocks."""
    @property
    def blocks(self) -> tuple[Cid, ...]:
        """Raw BLAKE3 links in file order, including repeats."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the DRISL fields with native CID links and digest bytes."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Check the version and exact fields of a decoded DRISL manifest."""
    @classmethod
    def store(cls, client: _CasClient, source: _BinaryReader, *, size: int, sha256: bytes, block_size: int = ..., window: int = 1) -> Self:
        """Store blocks in one pass and return the verified manifest.

        Read from the current position without seeking or closing the source.
        Short reads are combined into full blocks except for the last one.
        Call with_block_size on the result to record that layout instead of v1.
        One extra byte is requested to check EOF. Reader and store errors propagate.

        - A window above one holds up to that many blocks in memory and stores
          them with one put_many, which writes them to S3 at the same time.
        - Invalid limits or metadata raise ValueError before reading.
        - A wrong length, digest or write receipt raises IntegrityError.
        - Failure can leave blocks in the store. Publish the returned manifest
          separately with put_typed or embed its fields in another record.
        """
    def read_range(self, client: _CasClient, start: int, end: int) -> bytes:
        """Read bytes in [start, end), checking block CIDs and lengths, not SHA-256.

        Require 0 <= start <= end <= size or raise ValueError. Empty ranges
        fetch nothing. A fixed layout fetches only intersecting blocks. For v1,
        scan from the beginning through the requested end.
        """
    def iter_bytes(self, client: _CasClient, *, window: int = 1) -> Iterator[bytes]:
        """Read one verified block at a time and check the full file by the end.

        A missing block raises StoreError. A bad CID, length or digest raises
        IntegrityError. Earlier blocks may already have been yielded. Consume
        the entire iterator before accepting the file. A positive window above
        one prefetches at most that many blocks, never a whole multi-block file.
        """
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class ChunkManifest:
    """The digests of the chunks of some bytes, to check ranges of the bytes with.

    A CID can be checked only with all of its bytes at hand. A manifest
    splits the bytes into chunks of `chunk_size` bytes and keeps the digest of
    each, so any chunk can be checked alone. `SqliteDatabase.open` takes one
    as `verify`, to read a database by range from a store it does not trust.

    A manifest vouches for the bytes, so it must come from somewhere trusted:
    make it from bytes that are, or `load` it by a CID that is.

    >>> from covalence import Cas, ChunkManifest
    >>> manifest = ChunkManifest.of(bytes(100_000), chunk_size=65536)
    >>> manifest
    ChunkManifest(size=100000, chunk_size=65536, hash='blake3')
    >>> cas = Cas.memory()
    >>> ChunkManifest.load(cas, manifest.put(cas)).chunks
    2
    """
    @staticmethod
    def of(data: _BytesLike, *, chunk_size: int = 65536, hash: Hash | str | None = None) -> ChunkManifest:
        """The manifest of `data` in chunks of `chunk_size` bytes.

        - `chunk_size` is from 1 to 2**30; another size raises ValueError.
          Reading with the manifest fetches and checks whole chunks.
        - `hash` is the hash function of the digests: "blake3" (the default),
          "sha256", "sha512", "sha3_256" or "sha1". Another raises UnsupportedError.
        """
    @staticmethod
    def of_file(path: str | PathLike[str], *, chunk_size: int = 65536, hash: Hash | str | None = None) -> ChunkManifest:
        """The manifest of the file at `path`, as `of` makes it.

        The file is read in pieces, so it need not fit in memory. A file that
        cannot be read raises OSError.
        """
    @staticmethod
    def load(cas: Cas, cid: Cid) -> ChunkManifest | None:
        """The manifest that `cas` holds under `cid`, or None if missing.

        - Bytes that do not hash to `cid` raise IntegrityError.
        - Bytes that are not a manifest raise ValueError.
        """
    def put(self, cas: Cas) -> Cid:
        """Store the manifest in `cas` and return the CID that `load` takes.

        The manifest is stored as DRISL: a map of the hash function's code,
        the size, the chunk size and the digests.
        """
    @property
    def size(self) -> int:
        """The size in bytes of the content the manifest is of."""
    @property
    def chunk_size(self) -> int:
        """The size in bytes of each chunk but the last, which may be shorter."""
    @property
    def chunks(self) -> int:
        """The number of chunks."""
    @property
    def hash(self) -> Hash:
        """The hash function of the digests."""

@final
class SqliteDatabase:
    """A SQLite database held in a store, opened read-only.

    `SqliteDatabase.open` makes the bytes under a CID ready for SQLite, and
    `connect` gives connections that run SQL on them. The database is the
    bytes of its CID and never changes: every write to it raises SqliteError.

    >>> import sqlite3
    >>> from covalence import Cas, SqliteDatabase
    >>> source = sqlite3.connect(':memory:')
    >>> _ = source.execute('CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)')
    >>> _ = source.execute("INSERT INTO notes (body) VALUES ('first'), ('second')")
    >>> source.commit()
    >>> cas = Cas.memory()
    >>> cid = cas.put(source.serialize())
    >>> source.close()
    >>> database = SqliteDatabase.open(cas, cid)
    >>> with database.connect() as connection:
    ...     connection.execute('SELECT id, body FROM notes WHERE id > ?', (1,)).fetchall()
    [(2, 'second')]
    """
    @staticmethod
    def open(cas: Cas, cid: Cid, *, verify: Literal["download", "trusted-ranges", "blake3-ranges"] | ChunkManifest | None = None, max_bytes: int | None = None, block_size: int | None = None, fetch: Literal["read-ahead", "aligned", "exact"] = "read-ahead", fetch_bytes: int | None = None, cache: Literal["memory", "file", "none"] = "memory", cache_bytes: int | None = None, dir: str | PathLike[str] | None = None) -> SqliteDatabase | None:
        """Open the database whose bytes `cas` holds under `cid`, or None if missing.

        `verify` says how far the store is trusted:

        - "download", the default, does not trust it. All the bytes are
          downloaded to a private temporary file, and must hash to `cid` or
          IntegrityError is raised. At most `max_bytes` bytes are accepted,
          1 GiB by default; a larger database raises ValueError. A `cid` whose
          hash function is not BLAKE3, SHA-256 or SHA-1 raises UnsupportedError.
        - "trusted-ranges" reads byte ranges as queries need them, and trusts
          them: nothing checks the bytes against `cid`. Use it only for a
          store trusted as much as a local file.
        - A `ChunkManifest` reads byte ranges and checks every chunk against
          the manifest before SQLite sees it, so the store need not be
          trusted. What is read is the content the manifest is of; `cid` only
          says where to fetch. A stored size that is not the manifest's raises
          IntegrityError.
        - "blake3-ranges", ranges checked against a BLAKE3 `cid` itself, is
          not supported yet. It raises UnsupportedError before the store is
          asked anything, and never falls back to another mode.

        The other options matter only when ranges are read:

        - `block_size` is the size in bytes of the blocks that are fetched and
          cached: 4096 by default, from 1 to 2**30, or ValueError is raised.
          With a manifest the blocks are its chunks.
        - `fetch` sizes the request when a read misses the cache. "read-ahead",
          the default, fetches 64 KiB where reads begin, and four times as
          much each time reads go on from there, up to `fetch_bytes` (4 MiB by
          default). "aligned" fetches whole windows of `fetch_bytes` bytes,
          which it needs. "exact" fetches only what is read.
        - `cache` keeps fetched blocks for every connection: "memory" (the
          default), "file" for a private temporary file, or "none". It holds
          up to `cache_bytes` bytes, 32 MiB by default. A cache smaller than
          the database keeps a request to a quarter of what it holds, unless
          one read needs more: with "none", only what is read is fetched.

        `dir` is the directory of the local files, the download and the file
        cache: the system's temporary directory by default. The files are
        private: they have no name on Unix, and on Windows nothing else can
        read or write them. The system removes them once the database and its
        connections are gone.

        A store that fails raises StoreError. Whether the bytes are a SQLite
        database is found by `connect`.
        """
    def connect(self) -> SqliteConnection:
        """A new read-only connection to the database.

        - Connections share the database's cache, and each has SQLite's own
          page cache.
        - A connection opens no other database: `ATTACH` and `VACUUM INTO`
          raise SqliteError.
        - Bytes that do not start as a SQLite database does raise SqliteError;
          other damage raises it from the statement that reads it.
        - A read that fails raises its cause: IntegrityError for bytes that
          were refused, StoreError for a store that failed.
        """
    @property
    def cid(self) -> Cid:
        """The CID the database was opened with."""
    @property
    def size(self) -> int:
        """The size of the database in bytes."""
    def stats(self) -> dict[str, int]:
        """Counts of what has been read so far, by every connection.

        - "reads" and "read_bytes": the reads SQLite made of the database, and
          their bytes.
        - "fetches" and "fetched_bytes": the requests to the store for the
          database's bytes, and the bytes it gave. A download is one fetch.

        `reads - fetches` reads were answered by the cache or the local file.
        """
    def set_fetch(self, fetch: Literal["read-ahead", "aligned", "exact"], fetch_bytes: int | None = None) -> None:
        """Size requests from now on with `fetch` and `fetch_bytes`, as in `open`.

        This holds for every connection, and the cache keeps its blocks. It
        does nothing for a database that was downloaded.
        """

@final
class SqliteConnection:
    """A read-only connection to a `SqliteDatabase`, from `SqliteDatabase.connect`.

    `execute`, `cursor` and `close` are those of a DB-API connection (PEP
    249). There is nothing to commit: the database cannot change.

    - A connection can be used from any thread; it runs one statement at a
      time.
    - As a context manager it closes itself on exit.

    >>> import sqlite3
    >>> from covalence import Cas, SqliteDatabase
    >>> source = sqlite3.connect(':memory:')
    >>> _ = source.execute('CREATE TABLE t AS SELECT 1 AS x')
    >>> source.commit()
    >>> cas = Cas.memory()
    >>> connection = SqliteDatabase.open(cas, cas.put(source.serialize())).connect()
    >>> source.close()
    >>> list(connection.execute('SELECT x, :y FROM t', {'y': 'two'}))
    [(1, 'two')]
    >>> connection.close()
    """
    def execute(self, sql: str, parameters: _SqlParameters | None = None) -> SqliteCursor:
        """Run one SQL statement and return a cursor over its rows.

        - `parameters` fills the statement's placeholders: a sequence such as
          a tuple or a list for `?`, or a mapping such as a dict for `:name`,
          `@name` and `$name`, keyed by the name without its first character.
          Values are None, bool, int, float, str, bytes or bytearray. Another
          type raises TypeError, as do str and bytes in place of a sequence;
          an int outside 64 bits raises OverflowError.
        - A wrong number of values, a name without a value, more than one
          statement and no statement raise ValueError.
        - The statement runs to its end here. Its rows stay in memory until
          they are fetched: tuples of None, int, float, str and bytes.
        - SQL that SQLite refuses raises SqliteError, as do every write to
          the database, `ATTACH` and `VACUUM INTO`. Temporary tables can be
          written.
        - A read that fails raises its cause: IntegrityError for bytes that
          were refused, StoreError for a store that failed.
        """
    def cursor(self) -> SqliteCursor:
        """A new cursor, with no rows until it runs a statement."""
    def close(self) -> None:
        """Close the connection. Closing again does nothing.

        Statements raise SqliteError from then on. Cursors keep the rows they
        have.
        """
    def __enter__(self) -> Self:
        """The connection itself, for `with`."""
    def __exit__(self, *_exception: object) -> None:
        """Close the connection at the end of `with`, whatever was raised."""

@final
class SqliteCursor:
    """The rows of a statement, from `SqliteConnection.execute`.

    `description` and the `fetch` methods are those of a DB-API cursor (PEP
    249). Iterating a cursor gives its remaining rows.

    >>> import sqlite3
    >>> from covalence import Cas, SqliteDatabase
    >>> source = sqlite3.connect(':memory:')
    >>> _ = source.execute('CREATE TABLE t AS SELECT 1 AS x UNION SELECT 2 UNION SELECT 3')
    >>> source.commit()
    >>> cas = Cas.memory()
    >>> connection = SqliteDatabase.open(cas, cas.put(source.serialize())).connect()
    >>> source.close()
    >>> cursor = connection.execute('SELECT x, x * 1.5 AS y FROM t ORDER BY x')
    >>> [column[0] for column in cursor.description]
    ['x', 'y']
    >>> cursor.fetchone(), cursor.fetchall()
    ((1, 1.5), [(2, 3.0), (3, 4.5)])
    """
    def execute(self, sql: str, parameters: _SqlParameters | None = None) -> Self:
        """Run one SQL statement and return this cursor over its rows.

        The statement runs as in `SqliteConnection.execute`. The rows of the
        cursor's earlier statement are dropped, unless this one raises.
        """
    @property
    def description(self) -> tuple[tuple[str, None, None, None, None, None, None], ...] | None:
        """The columns of the last statement, or None if it has none.

        Each column is a tuple of its name and six None, as DB-API has it.
        It is None before any statement too.
        """
    def fetchone(self) -> tuple[_SqlValue, ...] | None:
        """The next row, or None when there are no more."""
    def fetchmany(self, size: int = 1) -> list[tuple[_SqlValue, ...]]:
        """The next `size` rows, or as many as are left."""
    def fetchall(self) -> list[tuple[_SqlValue, ...]]:
        """All the rows that are left."""
    def close(self) -> None:
        """Close the cursor and drop its rows. Closing again does nothing.

        The cursor raises SqliteError from then on.
        """
    def __iter__(self) -> Self: ...
    def __next__(self) -> tuple[_SqlValue, ...]: ...

class Verdict(enum.StrEnum):
    """The outcome of a check. Only PASS establishes acceptance."""

    PASS = "pass"
    FAIL = "fail"
    ERROR = "error"
    TIMEOUT = "timeout"
    INCONCLUSIVE = "inconclusive"

@final
class OciChecker:
    """Describe a checker pinned to an OCI manifest digest and resource bounds.

    Defaults allow 30 seconds, one CPU, 512 MiB of memory, 64 processes
    and 8 MiB of output. The runner is responsible for enforcement.
    """
    def __new__(cls, image: str, entrypoint: Sequence[str] | None = None, command: Sequence[str] | None = None, env: Mapping[str, str] | None = None, timeout_ms: int = ..., cpu_millicores: int = ..., memory_bytes: int = ..., pids: int = ..., output_bytes: int = ...) -> Self: ...
    @property
    def image(self) -> str:
        """SHA-256 manifest digest, independent of its registry."""
    @property
    def entrypoint(self) -> tuple[str, ...] | None:
        """Entrypoint override, or None to keep the image default."""
    @property
    def command(self) -> tuple[str, ...] | None:
        """Command override, or None to keep the image default."""
    @property
    def env(self) -> Mapping[str, str]:
        """Permitted environment overrides with fixed values."""
    @property
    def timeout_ms(self) -> int:
        """Wall-clock time limit in milliseconds."""
    @property
    def cpu_millicores(self) -> int:
        """CPU limit in thousandths of one core."""
    @property
    def memory_bytes(self) -> int:
        """Memory limit in bytes."""
    @property
    def pids(self) -> int:
        """Limit on the number of processes."""
    @property
    def output_bytes(self) -> int:
        """Output limit in bytes."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete v1 DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate all fields of a v1 DRISL map, including explicit defaults."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class CheckRequest:
    """Link a checker specification to named raw blocks, DRISL values or snapshots."""
    def __new__(cls, checker: Cid, inputs: Mapping[str, Cid]) -> Self: ...
    @classmethod
    def theorem(cls, checker: Cid, problem: Cid, *, solution: Cid | None = None, proof: Cid | None = None) -> Self:
        """Build a named request, omitting absent solution and proof links."""
    @property
    def checker(self) -> Cid:
        """DRISL link to the checker specification."""
    @property
    def inputs(self) -> Mapping[str, Cid]:
        """Named input links."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete v1 DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate all fields of a v1 DRISL map, including explicit defaults."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class CheckResult:
    """Record the reproducible answer to a check request."""
    def __new__(cls, request: Cid, verdict: Verdict, output: Cid | None = None, diagnostics: str | None = None, metrics: Mapping[str, int] | None = None) -> Self: ...
    @property
    def request(self) -> Cid:
        """DRISL link to the request."""
    @property
    def verdict(self) -> Verdict:
        """The checker's outcome."""
    @property
    def output(self) -> Cid | None:
        """Optional DRISL link to structured output."""
    @property
    def diagnostics(self) -> str | None:
        """Optional explanation of the answer."""
    @property
    def metrics(self) -> Mapping[str, int]:
        """Named integer measurements that contribute to the answer's identity."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete v1 DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate all fields of a v1 DRISL map, including explicit defaults."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class CheckRun:
    """Describe one execution with an unsigned receipt."""
    def __new__(cls, result: Cid, exit_code: int, elapsed_ms: int, log: Cid | None = None, artifacts: Mapping[str, Cid] | None = None) -> Self: ...
    @property
    def result(self) -> Cid:
        """DRISL link to the result."""
    @property
    def exit_code(self) -> int:
        """Exit code reported by the runner."""
    @property
    def elapsed_ms(self) -> int:
        """Elapsed time in milliseconds."""
    @property
    def log(self) -> Cid | None:
        """Optional link to the raw log bytes."""
    @property
    def artifacts(self) -> Mapping[str, Cid]:
        """Named artifact links, including directory snapshots."""
    def model_dump(self, *, mode: Literal["python"] = "python") -> dict[str, object]:
        """Return the complete v1 DRISL map with native CID links."""
    @classmethod
    def model_validate(cls, obj: object, /, *, strict: bool = True) -> Self:
        """Validate all fields of a v1 DRISL map, including explicit defaults."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

_K = TypeVar("_K")
_V = TypeVar("_V")
_D = TypeVar("_D")

@final
class CacheStats:
    """A snapshot of cumulative cache counters and current usage."""
    @property
    def hits(self) -> int:
        """Number of successful reads."""
    @property
    def misses(self) -> int:
        """Number of reads with no live entry."""
    @property
    def evictions(self) -> int:
        """Number of entries displaced to make room."""
    @property
    def entries(self) -> int:
        """Number of live entries."""
    @property
    def weight(self) -> int:
        """Total cost of live entries."""
    @property
    def budget(self) -> int:
        """Maximum total cost."""
    def __eq__(self, other: object, /) -> bool: ...

@disjoint_base
class MemoryLruCache(_Cache[_K, _V]):
    """A thread-safe, cost-budgeted cache with least-recently-used eviction.

    Keys must be hashable. The optional ttl is a lifetime in seconds from
    insertion. Reads refresh recency without extending the lifetime.
    """
    @classmethod
    def __class_getitem__(cls, key: object) -> GenericAlias: ...
    def __new__(cls, budget: int, *, ttl: float | None = None) -> Self: ...
    @overload
    def get(self, key: _K, /, default: None = None) -> _V | None:
        """Return a hit and mark it most recently used, or return default."""
    @overload
    def get(self, key: _K, /, default: _V) -> _V:
        """Return a hit and mark it most recently used, or return default."""
    @overload
    def get(self, key: _K, /, default: _D) -> _V | _D:
        """Return a hit and mark it most recently used, or return default."""
    def set(self, key: _K, value: _V, /, *, cost: int | None = None, ttl: float | None = None) -> None:
        """Replace an entry, charging at least one unit.

        The default cost is the byte length for bytes, bytearray and memoryview,
        or one for other values. An oversized replacement drops only its old
        entry. A ttl in seconds overrides the cache default for this write.
        """
    def get_or_set(self, key: _K, loader: Callable[[], _V], /, *, cost: int | None = None, ttl: float | None = None) -> _V:
        """Return a hit or call loader() and cache its result.

        The loader runs outside the lock. Racing misses may each call it.
        """
    @overload
    def pop(self, key: _K, /) -> _V | None:
        """Remove key and return its value, or return default on a miss."""
    @overload
    def pop(self, key: _K, /, default: _D) -> _V | _D:
        """Remove key and return its value, or return default on a miss."""
    def delete(self, key: _K, /) -> bool:
        """Remove key and report whether it was live."""
    def clear(self) -> None:
        """Drop all entries and retain cumulative counters."""
    def stats(self) -> CacheStats:
        """Return a frozen snapshot of counters, usage and budget."""
    def __len__(self) -> int: ...
    def __contains__(self, key: object, /) -> bool: ...
    def __getitem__(self, key: _K, /) -> _V: ...
    def __setitem__(self, key: _K, value: _V, /) -> None: ...
    def __delitem__(self, key: _K, /) -> None: ...

@final
class NoopCache(MemoryLruCache[_K, _V]):
    """A zero-budget cache that always misses."""
    def __new__(cls) -> Self: ...

@final
class Document:
    """A document identified by bytes, with pre-split text, filters and an opaque payload.

    Text values are sequences of words numbered from zero or (word, position) pairs.
    Terms and integers may repeat a name. Appending replaces the same ID."""
    def __new__(cls, id: bytes, *, text: dict[str, Sequence[str | tuple[str, int]]] | None = ..., terms: Sequence[tuple[str, str]] = ..., ints: Sequence[tuple[str, int]] = ..., payload: bytes = ...) -> Self: ...

@final
class Query:
    """A search or deletion predicate. Combine with &, | and ~."""
    @staticmethod
    def id(id: bytes) -> Query:
        """Match a document ID."""
        ...
    @staticmethod
    def term(name: str, value: str) -> Query:
        """Match an exact filter value."""
        ...
    @staticmethod
    def term_prefix(name: str, prefix: str) -> Query:
        """Match filter values starting with prefix."""
        ...
    @staticmethod
    def word(field: str, word: str) -> Query:
        """Match one word in a declared text field."""
        ...
    @staticmethod
    def word_prefix(field: str, prefix: str) -> Query:
        """Match a word starting with prefix."""
        ...
    @staticmethod
    def phrase(field: str, words: Sequence[str]) -> Query:
        """Match words at consecutive positions."""
        ...
    @staticmethod
    def int(name: str, low: builtins.int | None = ..., high: builtins.int | None = ..., *, include_low: bool = ..., include_high: bool = ...) -> Query:
        """Match any integer within the bounds. None means unbounded."""
        ...
    @staticmethod
    def all(queries: Sequence[Query]) -> Query:
        """Require every predicate. An empty sequence matches everything."""
        ...
    @staticmethod
    def any(queries: Sequence[Query]) -> Query:
        """Require at least one predicate. An empty sequence matches nothing."""
        ...
    @staticmethod
    def not_(query: Query) -> Query:
        """Match documents outside the predicate."""
        ...
    @staticmethod
    def boost(query: Query, factor: float) -> Query:
        """Multiply the score by a positive factor."""
        ...
    def __and__(self, other: Query, /) -> Query: ...
    def __or__(self, other: Query, /) -> Query: ...
    def __invert__(self) -> Query: ...

@final
class Sort:
    """A sort key. Missing values sort last and ties break by ascending ID."""
    @staticmethod
    def score() -> Sort:
        """Highest score first."""
        ...
    @staticmethod
    def asc(name: str) -> Sort:
        """Smallest integer first, using the minimum per document."""
        ...
    @staticmethod
    def desc(name: str) -> Sort:
        """Largest integer first, using the maximum per document."""
        ...

@final
class Position:
    """A page cursor. Reuse score cursors only on the same root."""
    def __new__(cls, keys: Sequence[int | float | None], id: bytes) -> Self: ...
    @property
    def id(self) -> bytes:
        """The document ID as bytes."""
        ...
    @property
    def keys(self) -> list[int | float | None]:
        """Scores are floats and integer keys are ints or None, in sort order."""
        ...

@final
class Hit:
    """A matching document's position and payload."""
    @property
    def position(self) -> Position:
        """Sort keys and ID for the next page."""
        ...
    @property
    def payload(self) -> bytes:
        """The bytes supplied by the writer."""
        ...

@final
class SearchPolicy:
    """Merge similarly sized segments or reclaim deleted documents."""
    def __new__(cls, *, fanout: int = ..., floor_bytes: int = ..., max_bytes: int = ..., max_deleted_percent: int = ...) -> Self: ...

@final
class SearchEngine:
    """How a store writes and reads segments. Settings never change answers.

    An index can change them at any time. compression_level (1 to 22) and
    block_bytes change the bytes of new segments. writer_bytes sizes the table of
    words while writing, and cached_blocks is how many decompressed payload
    blocks each open segment keeps."""
    def __new__(cls, *, writer_bytes: int = ..., compression_level: int = ..., block_bytes: int = ..., cached_blocks: int = ...) -> Self: ...

@final
class Merge:
    """A completed merge to apply at the same or a later root."""

@final
class SearchSnapshot:
    """One immutable root, open for searches without store I/O."""
    def search(self, query: Query, *, order: Sequence[Sort], limit: int, after: Position | None = ...) -> list[Hit]:
        """Return up to limit live hits after the optional position. An empty order sorts by ID."""
        ...

@final
class SegmentStore:
    """Search indexes on a CAS. The caller publishes and retains roots.

    Calls block and release the GIL. Open only roots from trusted writers."""
    def __new__(cls, cas: Cas, *, cache_bytes: int = ..., engine: SearchEngine | None = ...) -> Self: ...
    def create(self, text: Sequence[str]) -> Cid:
        """Create an empty index with these text field names."""
        ...
    def append(self, root: Cid, *, add: Sequence[Document] = ..., delete: Sequence[Query] = ...) -> Cid:
        """Delete matches, then add or replace documents in one new root."""
        ...
    def compact(self, root: Cid, policy: SearchPolicy | None = ...) -> Cid | None:
        """Merge once, returning a new root or None if no merge is needed."""
        ...
    def merge(self, root: Cid, policy: SearchPolicy | None = ...) -> Merge | None:
        """Write a merged segment without publishing it, or return None if not needed."""
        ...
    def apply(self, root: Cid, merge: Merge) -> Cid | None:
        """Carry later deletes across a merge. Return None if an input is gone."""
        ...
    def open(self, root: Cid) -> SearchSnapshot:
        """Open an immutable snapshot for searching."""
        ...
    def blocks(self, root: Cid) -> frozenset[Cid]:
        """List all blocks needed by this root, including its manifest."""
        ...

class WasmError(Error):
    """A WebAssembly failure with a stable string kind."""

    kind: Literal[
        "InvalidModule", "ForbiddenImport", "InvalidAbi", "MemoryLimit",
        "OutputLimit", "OutOfBounds", "OutOfFuel", "CpuLimit", "DeadlineExceeded",
        "Cancelled", "Trap", "Unsupported", "CompileLimit", "Host",
    ]

@final
class Limits:
    """Admission, linear memory, table and byte transfer limits."""

    def __new__(
        cls, *, module_bytes: int = 8_388_608, memory_bytes: int = 67_108_864,
        table_elements: int = 65_536, input_bytes: int = 1_048_576,
        output_bytes: int = 1_048_576,
    ) -> Self: ...

@final
class Budget:
    """Per-call fuel, thread CPU time and wall time, with a shared cancellation flag.

    Both times are in milliseconds and start at each run.
    """

    def __new__(
        cls, *, fuel: int = 10_000_000, cpu_ms: int | None = None,
        deadline_ms: int | None = None,
    ) -> Self: ...
    def cancel(self) -> None:
        """Stop current and future calls using this budget."""

@final
class WasmRuntime:
    """A native WebAssembly engine with a cache weighted by compiled image bytes."""

    def __new__(
        cls, limits: Limits | None = None, *, cache_bytes: int = 8_388_608,
    ) -> Self: ...
    def compile(self, source: bytes, *, expected: Cid | None = None) -> CompiledModule:
        """Compile import-free module bytes, verifying the optional raw CID before cache lookup."""
    def cache_stats(self) -> CacheStats:
        """Return a snapshot of compiled module cache usage and counters."""

@final
class CompiledModule:
    """A reusable module that creates a fresh instance for every call."""

    def run(self, input: bytes, budget: Budget | None = None) -> bytes:
        """Run with the given bytes and return an owned copy of the guest answer."""
