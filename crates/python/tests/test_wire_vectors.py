"""Replay the Rust suites' wire vectors through the public Python binding."""

import json
from pathlib import Path

import pytest
from covalence import Cid, Value

DASL_TESTS = Path(__file__).resolve().parents[2] / "lib/dasl/tests"

OUTSIDE_VALUE_LIMITS = {
    "largest CBOR integer, 2^64-1",
    "smallest CBOR integer, -(2^64)",
    "smallest unsigned bigint",
    "highest negative bigint",
    "64-bit floats only",
    "zero float64",
    "64-bit subnormal number",
}


def _lean_vectors(kind: str):
    path = DASL_TESTS / "vectors" / f"{kind}-vectors.jsonl"
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]


@pytest.mark.parametrize(
    "vector",
    [vector for vector in _lean_vectors("cid") if vector["format"] == "cid64"],
    ids=lambda vector: vector["name"],
)
def test_lean_cid_vectors(vector) -> None:
    source = (
        bytes.fromhex(vector["input"]) if "input" in vector else vector["input_text"]
    )
    if "error" in vector:
        with pytest.raises(ValueError):
            Cid(source)
        return

    cid = Cid(source)
    assert bytes(cid).hex() == vector["bytes"]
    assert str(cid) == vector["text"]
    assert cid.codec.code == vector["codec"]
    assert cid.hash.code == vector["hash"]


@pytest.mark.parametrize("vector", _lean_vectors("dasl"), ids=lambda vector: vector["name"])
def test_lean_dasl_vectors(vector) -> None:
    decode, source = (
        (Value.decode, bytes.fromhex(vector["drisl"]))
        if "drisl" in vector
        else (Value.from_json, vector["json"])
    )
    if "error" in vector:
        with pytest.raises(ValueError):
            decode(source)
        return

    value = decode(source)
    assert value.encode().hex() == vector["encoded"]
    assert value.to_json() == vector["canonical"]
    assert [str(link) for link in value.links()] == vector["links"]


def _dasl_fixtures():
    for path in sorted((DASL_TESTS / "fixtures").glob("*.json")):
        for vector in json.loads(path.read_text(encoding="utf-8")):
            outside_limits = vector["name"] in OUTSIDE_VALUE_LIMITS
            in_profile = {"basic", "dag-cbor", "dasl-cid"}.intersection(vector["tags"])
            if not outside_limits and (not in_profile or vector["type"] == "invalid_out"):
                continue
            assert vector["type"] in {"roundtrip", "invalid_in"}
            accepted = not outside_limits and vector["type"] == "roundtrip"
            yield pytest.param(
                bytes.fromhex(vector["data"]),
                accepted,
                id=f"{path.stem}-{vector['name']}",
            )


@pytest.mark.parametrize("data, accepted", list(_dasl_fixtures()))
def test_pinned_dasl_vectors(data: bytes, accepted: bool) -> None:
    if accepted:
        assert Value.decode(data).encode() == data
    else:
        with pytest.raises(ValueError):
            Value.decode(data)
