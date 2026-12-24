"""The four corner workloads through the verified and cached Python clients."""

import pytest
from covalence import Cas, Cid
from covalence.cache import MemoryLruCache
from covalence.cas import CachedCas, CasClient, VerifiedCas

from .harness import Measure, Shape

shapes = pytest.mark.parametrize("shape", Shape.ALL, ids=lambda shape: shape.name)


@shapes
def test_put(measure: Measure, shape: Shape) -> None:
    """Write the blob once, and check the store's receipt."""
    data = shape.payload()
    measure.cold(
        f"python_client/put/{shape.name}",
        ops=1,
        payload_bytes=len(data),
        store=Cas.memory,
        setup=VerifiedCas,
        run=lambda client: client.put(data),
        expected=Cid.of(data),
    )


@shapes
@pytest.mark.parametrize("cache", ["cold", "warm"])
def test_read(measure: Measure, shape: Shape, cache: str) -> None:
    """Read the blob, or ranges of it, through a cache of verified blocks."""
    data, windows = shape.payload(), shape.windows()

    def setup(client: CasClient) -> tuple[CachedCas, Cid]:
        key = client.put(data)
        return CachedCas(MemoryLruCache[Cid, bytes](2 * len(data)), client), key

    def run(state: tuple[CachedCas, Cid]) -> list[bytes]:
        client, key = state
        return [(client.get(key) or b"")[window] for window in windows]

    (measure.cold if cache == "cold" else measure.warm)(
        f"python_client/read_{cache}/{shape.name}",
        ops=shape.reads,
        payload_bytes=shape.payload_bytes,
        store=Cas.memory,
        setup=setup,
        run=run,
        expected=[data[window] for window in windows],
    )
