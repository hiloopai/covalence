"""Count bytes per ten returned payloads on cold and open snapshots."""

import pytest
from covalence import Cas, Cid
from covalence.cas import CasClient
from covalence.search import Document, Query, SegmentStore, Snapshot, Sort

from .harness import Measure, native


@pytest.mark.parametrize("cache", ["cold", "warm"])
def test_search(measure: Measure, cache: str) -> None:
    docs = [Document(i.to_bytes(4, "big"), text={"t": ["common"]}, payload=b"word")
            for i in range(1000)]
    q = Query.word("t", "common")
    order = [Sort.score()]

    def setup(client: CasClient) -> tuple[SegmentStore, Cid, Snapshot | None]:
        store = SegmentStore(native(client), cache_bytes=0)
        root = store.append(store.create(["t"]), add=docs)
        return store, root, store.open(root) if cache == "warm" else None

    def run(state: tuple[SegmentStore, Cid, Snapshot | None]) -> list[bytes]:
        store, root, snapshot = state
        hits = (snapshot or store.open(root)).search(q, order=order, limit=10)
        return [h.payload for h in hits]

    (measure.cold if cache == "cold" else measure.warm)(
        f"python_search/common_{cache}/1k", ops=1, payload_bytes=40,
        store=Cas.memory, setup=setup, run=run, expected=[b"word"] * 10,
    )
