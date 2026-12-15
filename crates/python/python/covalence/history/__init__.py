"""Import and verify one immutable source part and its derived CAS indexes."""

import typing
from dataclasses import dataclass

from covalence import Cas, _native


@dataclass(frozen=True)
class Source:
    """Identify a compressed or uncompressed upstream part by its exact bytes."""

    upstream: str
    version: str
    size: int
    sha256: str
    attribution: str

    def check(self, data: bytes) -> None:
        """Reject bytes that differ from the independently supplied pin."""
        _native._history_check(self, data)


@dataclass(frozen=True)
class Projection:
    """Name the derived roots and the adapter's completed-part cursor."""

    roots: dict[str, str]
    cursor: dict[str, str | int]


class Adapter(typing.Protocol):
    """Translate checked source bytes into deterministic, linked CAS blocks."""

    @property
    def input_schema(self) -> str:
        """The accepted source format."""
        ...

    @property
    def translation(self) -> str:
        """The versioned output format."""
        ...

    def derive(self, cas: Cas, data: bytes) -> Projection:
        """Return only after the complete part has been consumed."""
        ...


@dataclass(frozen=True)
class Manifest:
    """Describe one translation. Use dataclasses.asdict for the portable JSON form."""

    schema: str
    source: Source
    input_schema: str
    translation: str
    raw_root: str
    derived: Projection

    @classmethod
    def from_dict(cls, value: dict[str, typing.Any]) -> typing.Self:
        """Decode the version-one JSON envelope. Verification requires a trusted pin."""
        try:
            fields = dict(
                value, source=Source(**value["source"]), derived=Projection(**value["derived"])
            )
            manifest = cls(**fields)
        except (KeyError, TypeError) as exc:
            raise ValueError("expected the v1 manifest fields") from exc
        _native._history_validate(manifest)
        return manifest


def load(cas: Cas, source: Source, adapter: Adapter, data: bytes) -> Manifest:
    """Check the pin, retain the same bytes, and index them before returning a manifest."""
    return _native._history_load(cas, source, adapter, data)


def verify(cas: Cas, source: Source, adapter: Adapter, manifest: Manifest) -> None:
    """Replay the checked raw block in scratch and check all durable derived links.

    The caller supplies the trusted source pin and adapter. No verification write
    goes to the store under test. The scratch store can hold the full projection.
    """
    _native._history_verify(cas, source, adapter, manifest)
