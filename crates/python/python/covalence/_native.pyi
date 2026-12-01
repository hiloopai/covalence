import builtins
from pathlib import Path
from collections.abc import Iterable, Sequence
from os import PathLike
from typing import Any, BinaryIO, Literal, Protocol, Self, TypeAlias, final

from _typeshed import SupportsWrite as _SupportsWrite

from typing_extensions import disjoint_base

from . import Fact
from . import config as config

__all__ = [
    "__version__",
    "Codec",
    "Hash",
    "Cid",
    "DigestAccumulator",
    "DigestResult",
    "digest_fileobj",
    "Value",
    "Vfs",
    "TreeSnapshot",
    "Kv",
    "Cas",
    "Blob",
    "BlobFact",
    "Error",
    "IntegrityError",
    "StoreError",
    "DeniedError",
    "UnavailableError",
    "UnsupportedError",
    "config",
    "LeanExport",
    "LeanGraphDatabase",
    "LeanGraphView",
    "lean_graph_extract",
    "lean_olean_facts",
]

__version__: str

def _history_delta(base: bytes, target: bytes) -> tuple[int, int, bytes]:
    """Split target bytes into an unchanged prefix, unchanged suffix and replacement."""
def _history_patch(base: bytes, prefix: int, suffix: int, middle: bytes) -> bytes:
    """Apply a history delta, rejecting ranges that overlap or exceed the base."""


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

_BytesLike: TypeAlias = bytes | bytearray
_DigestAlgorithms: TypeAlias = Literal["sha256", "blake3", "both"]
_NativeInput: TypeAlias = None | bool | int | str | _BytesLike | Cid | Value | list[Any] | tuple[Any, ...] | dict[str, Any]
_Native: TypeAlias = None | bool | int | str | bytes | Cid | list["_Native"] | dict[str, "_Native"]

class _BinaryReader(Protocol):
    def read(self, size: int, /) -> _BytesLike: ...

class Error(Exception):
    """The base class of IntegrityError, StoreError and UnsupportedError."""
class IntegrityError(Error, ValueError):
    """Data does not match its CID."""
class StoreError(Error, OSError):
    """The storage under a store failed."""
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
    def __str__(self) -> str: ...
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
    def __new__(cls, value: _NativeInput) -> Self: ...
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
    def cid(self) -> Cid:
        """The CID of the DRISL encoding, hashed with BLAKE3.

        This is the CID `Cas.put_value` returns.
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
    def __deepcopy__(self, memo: dict[int, Any], /) -> Self:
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
    def __deepcopy__(self, memo: dict[int, Any], /) -> Self:
        """A fact over the same source: facts are read-only."""
    def __eq__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class Cas:
    """A content-addressed store, which finds bytes by their CIDs.

    Build one with `memory`, `sqlite_simple`, `fossil`, `fossil_repository`
    or `kv`. `sqlite` is an alias for `sqlite_simple`. Writable stores'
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

        Checks that the store keeps each under its CID. A SQLite store writes
        them in one transaction; others store them one at a time. On an
        error, some may be stored.
        """
    def put_value(self, value: _NativeInput, *, profile: Literal["strict", "bdasl"] = "strict") -> Cid:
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

        None if missing. No store checks ranges yet.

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
        ...

    @property
    def path(self) -> Path:
        """The path of the opened graph database."""
        ...

    def meta(self) -> list[tuple[str, str]]:
        """Provenance: project, commit, toolchain, … (the `meta` table)."""
        ...

    def counts(self) -> tuple[int, int, int, int]:
        """Counts: declarations (scanned), all nodes, edges, modules."""
        ...

    def view(self, toml: str | None=None, file: Path | None=None, set: list[str]=...) -> LeanGraphView:
        """A view from a filter configuration: TOML text, a file (TOML or
JSON), and `KEY=VALUE` overrides, in that order."""
        ...

    def analyze(self, view: LeanGraphView, analyses: list[str]=..., roots: list[str]=..., params: str | None=None, trust: list[str]=..., trust_profile: Path | None=None, top: int=15) -> str:
        """Runs analyses on a view; returns JSON `{analysis: {metrics,
decl_scores, module_scores, groups, notes}}`."""
        ...

    def store(self, scope: str, analysis: str, output: str, params: str | None=None, filter: str | None=None) -> int:
        """Stores an analysis output (JSON as `covalence.LeanGraphDatabase.analyze` returns
per analysis) under a scope; returns the run id. The viewer shows the
scores under "Top" and the metrics under "Metrics"."""
        ...

    def cone(self, roots: list[str], mode: str='statement', subjects: list[str]=..., trust: list[str]=..., trust_profile: Path | None=None, reverse: bool=False) -> list[str]:
        """The cone of some declarations (keys) on the raw graph."""
        ...

    def path_between(self, view: LeanGraphView, a: str, b: str) -> list[str] | None:
        """A shortest dependency path between two declarations in a view."""
        ...

    def decl(self, key: str) -> str:
        """One declaration's record, as JSON."""
        ...

    @staticmethod
    def analyses() -> list[tuple[str, str, bool]]:
        """The names of the analyses, with their descriptions."""
        ...

@final
class LeanGraphView:
    """A filtered, folded view: its nodes and edges, materialised."""

    def __len__(self) -> int:
        """Return the number of declarations in this view."""
        ...

    def edge_count(self) -> int:
        """The number of (deduplicated) edges."""
        ...

    def config(self) -> str:
        """The filter configuration, as JSON."""
        ...

    def keys(self) -> list[str]:
        """The node keys, in local order."""
        ...

    def export(self, format: str) -> str:
        """The view in an export format: `json` (`lean-graph.subgraph.v1`),
`node-link` (NetworkX), `graphml`, `sil-graph`."""
        ...

    def node_columns(self) -> dict[str, list | tuple[bytes, str]]:
        """Node columns: strings as lists, numbers as `(bytes, dtype)`."""
        ...

    def edge_columns(self) -> dict[str, list | tuple[bytes, str]]:
        """Edge columns: `source`, `target` (local node indices), `kinds` (a
bit mask over `kind_names`), `weight` (merged declaration edges)."""
        ...

def lean_graph_extract(db: Path, facts: Path | None=None, roots: list[str]=..., cache: Path | None=None, only: list[str]=..., force: bool=False) -> str:
    ...

@final
class LeanExport:
    """A structurally validated Lean-NDJSON 3.1.0 export; this does not check proofs."""
    @staticmethod
    def from_ndjson(data: bytes, *, max_bytes: int = 268435456, max_line_bytes: int = 16777216, max_events: int = 4000000) -> LeanExport:
        """Decode NDJSON with byte, line and event budgets."""
        ...
    def to_ndjson(self) -> bytes:
        """Return the export as one compact JSON event per line."""
        ...
    def to_dag(self) -> tuple[str, dict[str, bytes]]:
        """Return the manifest CID and a dictionary of CID to encoded DRISL blocks."""
        ...
    @staticmethod
    def from_dag(root: str, blocks: dict[str, bytes], *, max_bytes: int = 268435456) -> LeanExport:
        """Verify supplied DAG blocks and reconstruct a validated NDJSON export."""
        ...
    def dependencies(self, max_visits: int = 20000000) -> str:
        """Return declaration dependency names as JSON, preserving name segments."""
        ...
    def axiom_closure_digest(self, name: str) -> str:
        """Compute the declaration-closure CID of an axiom in a trusted export."""
        ...
    def check_nanoda(self, executable: Path, digest: str, allowed_axioms: list[tuple[str, str]] | None = None, *, timeout: float = 60.0, threads: int = 1, nat_extension: bool = False, string_extension: bool = False) -> str:
        """Run a pinned nanoda executable with an explicit axiom policy and timeout."""
        ...

def lean_olean_facts(module: str, parts: list[Path]) -> str:
    """Decode local-module facts from the explicitly supplied ordered object-file parts."""
    ...
