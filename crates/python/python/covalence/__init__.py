"""Python bindings for Covalence."""
import abc
import os as _os

from . import config

from ._native import (
    ArchiveCodec,
    Blob,
    BlobFact,
    Cas,
    ChunkManifest,
    Cid,
    Codec,
    DigestAccumulator,
    DigestResult,
    Error,
    Hash,
    IntegrityError,
    Kv,
    SchemaError,
    SqliteConnection,
    SqliteCursor,
    SqliteDatabase,
    SqliteError,
    StoreError,
    DeniedError,
    UnavailableError,
    UnsupportedError,
    Value,
    Vfs,
    __version__,
    digest_fileobj,
)


class Fact(abc.ABC):
    """An interface for bytes and the CID they claim to hash to.

    BlobFact is checked; isinstance(x, Fact) alone proves nothing.
    """

    __slots__ = ()

    @property
    @abc.abstractmethod
    def cid(self) -> Cid:
        """The CID the bytes claim to hash to."""

    @abc.abstractmethod
    def value(self) -> Value:
        """The bytes decoded as the CID's codec says."""


Fact.register(BlobFact)

__all__ = [
    "ArchiveCodec",
    "Blob",
    "BlobFact",
    "Cas",
    "ChunkManifest",
    "Cid",
    "Codec",
    "DigestAccumulator",
    "DigestResult",
    "Error",
    "Fact",
    "Hash",
    "IntegrityError",
    "Kv",
    "SchemaError",
    "SqliteConnection",
    "SqliteCursor",
    "SqliteDatabase",
    "SqliteError",
    "StoreError",
    "DeniedError",
    "UnavailableError",
    "UnsupportedError",
    "Value",
    "Vfs",
    "__version__",
    "config",
    "digest_fileobj",
]

if _os.name == "posix":
    from . import tree as tree
    from ._native import TreeSnapshot as TreeSnapshot

    __all__ += ["TreeSnapshot", "tree"]
from ._native import LeanGraphDatabase, LeanGraphView
__all__ += ["LeanGraphDatabase", "LeanGraphView"]

from ._native import LeanExport
__all__ += ["LeanExport"]
