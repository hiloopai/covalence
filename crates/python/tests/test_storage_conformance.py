"""Stable CID conversions and ownership at the installed Python boundary."""

import gc
import json
from collections.abc import Callable
from pathlib import Path
from typing import TypedDict

import pytest
from covalence import Cas, Cid, Kv


class StorageCid(TypedDict):
    name: str
    payload_hex: str
    cid: str
    wire_hex: str


VECTORS: list[StorageCid] = json.loads(
    (
        Path(__file__).resolve().parents[2] / "lib/dasl/tests/vectors/storage-cids.json"
    ).read_text()
)


class TestStorageBinding:
    @pytest.mark.parametrize(
        "vector", VECTORS, ids=[vector["name"] for vector in VECTORS]
    )
    def test_shared_cid_vectors(self, vector: StorageCid) -> None:
        cas = Cas.memory()
        cid = Cid(vector["cid"])
        payload = bytes.fromhex(vector["payload_hex"])
        assert Cid(bytes.fromhex(vector["wire_hex"])) == cid
        assert bytes(cid) == bytes.fromhex(vector["wire_hex"])
        assert Cid.of(payload) == cid
        assert cas.put(payload) == cid
        assert cas.get(cid) == payload

    def test_owned_values_survive_caller_store_references(
        self, local_cas_factory: Callable[[], Cas]
    ) -> None:
        cas = local_cas_factory()
        cid = cas.put(b"owned bytes")
        fact = cas.get_fact(cid)
        data = cas.get(cid)
        del cas
        gc.collect()
        assert fact is not None
        assert fact.cid == cid
        assert fact.read_all() == b"owned bytes"
        assert data == b"owned bytes"
        assert Cas.memory().get(cid) is None
        assert Cas.sqlite().get(cid) is None

    def test_cas_retains_its_kv_backend(self) -> None:
        kv = Kv.memory()
        cas = Cas.kv(kv)
        cid = cas.put(b"retained backend")
        del kv
        gc.collect()
        assert cas.get(cid) == b"retained backend"

    @pytest.mark.parametrize(
        "payload",
        (b"", b"\x00\xff", b"x" * 2_400_000),
        ids=["empty", "binary", "large"],
    )
    def test_kv_values_survive_caller_store_references(self, payload: bytes) -> None:
        kv = Kv.memory()
        kv.put(payload, payload)
        value = kv.get(payload)
        del kv
        gc.collect()
        assert value == payload
        assert Kv.memory().get(payload) is None
