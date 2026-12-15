"""Cost accounting and verification boundaries of keyed caches."""

import gc
import time
import weakref

import pytest
from covalence import Cas, Cid, IntegrityError, Value
from covalence.cache import Cache, MemoryLruCache, NoopCache, cached
from covalence.cas import CachedCas, get_typed, put_typed
from covalence.checker import OciChecker


def test_lru_evicts_by_cost_and_refunds_replacements() -> None:
    cache: Cache[str, int] = MemoryLruCache(4)
    cache.set("a", 1, cost=2)
    cache.set("b", 2)
    cache.set("c", 3)
    assert cache.get("a") == 1
    cache.set("d", 4, cost=2)
    assert cache.get("b") is None
    assert cache.get("c") is None
    assert cache.get("a") == 1

    cache.set("a", 5)
    cache.set("e", 6)
    assert cache.get("d") == 4
    cache.set("d", 7, cost=5)
    assert cache.get("d") is None
    assert cache.get("a") == 5
    assert cache.get("e") == 6


def test_empty_entries_are_bounded_and_invalid_writes_preserve_hits() -> None:
    cache = MemoryLruCache[str, bytes | None](1)
    cache.set("a", b"", cost=0)
    cache.set("b", b"", cost=0)
    assert cache.get("a") is None
    for invalid in (-1, True):
        with pytest.raises(ValueError):
            MemoryLruCache[str, bytes](invalid)
        with pytest.raises(ValueError):
            cache.set("b", b"x", cost=invalid)
    assert cache.get("b") == b""
    cache["b"] = None
    assert "b" in cache and cache["b"] is None


class Store:
    """Let tests remove or corrupt upstream blocks independently of the cache."""

    def __init__(self) -> None:
        self.blocks: dict[Cid, bytes] = {}

    def put(self, data: bytes, /) -> Cid:
        cid = Cid.of(data)
        self.blocks[cid] = data
        return cid

    def get(self, cid: Cid, /) -> bytes | None:
        return self.blocks.get(cid.to_raw())


def test_typed_write_warms_both_codecs_only_for_this_authority() -> None:
    upstream = Store()
    client = CachedCas(MemoryLruCache[Cid, bytes](1024), upstream)
    checker = OciChecker("sha256:" + "01" * 32)
    cid = put_typed(client, checker)
    data = upstream.blocks.pop(cid.to_raw())
    assert client.get(cid) == data
    assert get_typed(client, cid, OciChecker) == checker

    other = CachedCas(MemoryLruCache[Cid, bytes](1024), Cas.memory())
    assert get_typed(other, cid, OciChecker) is None


def test_miss_then_read_through_preserves_sha256_and_charges_bytes() -> None:
    upstream = Store()
    data = Value("payload").encode()
    cid = Cid.of(data, "sha256", "drisl")
    client = CachedCas(MemoryLruCache[Cid, bytes](len(data)), upstream)
    assert client.get(cid) is None
    upstream.blocks[cid.to_raw()] = data
    assert client.get(cid) == data
    upstream.blocks.clear()
    assert client.get(cid.to_raw()) == data
    assert client.get(Cid.of(data)) is None

    empty = client.put(b"")
    upstream.blocks.clear()
    assert client.get(empty) == b""
    assert client.get(cid) is None


def test_bad_receipts_and_corrupt_reads_never_populate_the_cache() -> None:
    class BadStore(Store):
        def put(self, data: bytes, /) -> Cid:
            return Cid.of(data, codec="drisl")

    upstream = BadStore()
    cache = MemoryLruCache[Cid, bytes](32)
    client = CachedCas(cache, upstream)
    cid = Cid.of(b"x")
    with pytest.raises(IntegrityError):
        client.put(b"x")
    assert cache.get(cid) is None
    upstream.blocks[cid] = b"wrong"
    with pytest.raises(IntegrityError):
        client.get(cid)
    assert cache.get(cid) is None


def test_custom_cache_failures_propagate_even_with_a_good_upstream_block() -> None:
    class BrokenCache:
        def get(self, key: Cid, /, default: object = None) -> bytes:
            return b"wrong"

        def set(
            self, key: Cid, value: bytes, /, *, cost: int | None = None, ttl: float | None = None
        ) -> None:
            raise OSError("cache unavailable")

    upstream = Cas.memory()
    client = CachedCas(BrokenCache(), upstream)
    cid = Cid.of(b"x")
    with pytest.raises(OSError, match="cache unavailable"):
        client.put(b"x")
    assert upstream.get(cid) == b"x"
    with pytest.raises(IntegrityError):
        client.get(cid)


@pytest.mark.parametrize("cache", [NoopCache[Cid, bytes](), MemoryLruCache[Cid, bytes](0)])
def test_disabled_cache_always_consults_upstream(cache: Cache[Cid, bytes]) -> None:
    upstream = Store()
    client = CachedCas(cache, upstream)
    cid = client.put(b"")
    assert client.get(cid) == b""
    upstream.blocks.clear()
    assert client.get(cid) is None


def test_mapping_and_stats_with_automatic_byte_cost() -> None:
    cache = MemoryLruCache[str, object](6)
    cache["a"] = b"ab"
    cache["b"] = bytearray(b"cd")
    cache["c"] = memoryview(bytes(4)).cast("H")
    assert len(cache) == 2 and "a" not in cache
    assert cache["b"] == b"cd"
    assert cache.get("a", "missing") == "missing"
    s = cache.stats()
    assert (s.entries, s.weight, s.budget) == (2, 6, 6)
    assert (s.hits, s.misses, s.evictions) == (1, 1, 1)
    with pytest.raises(AttributeError):
        s.entries = 0  # type: ignore[misc]

    assert cache.pop("b") == b"cd"
    assert cache.pop("b", 42) == 42
    del cache["c"]
    with pytest.raises(KeyError):
        del cache["c"]
    with pytest.raises(KeyError):
        _ = cache["a"]
    cache["d"] = False
    cache.clear()
    assert not cache and cache.stats().weight == 0
    assert s.entries == 2


def test_ttl_override_expiration_and_invalid_replacements() -> None:
    cache = MemoryLruCache[str, int](2, ttl=0)
    cache["a"] = 1
    assert cache.get("a") is None
    cache.set("b", 1, ttl=60)
    for invalid in (-1, float("inf"), float("nan")):
        with pytest.raises(ValueError):
            cache.set("b", 2, ttl=invalid)
    assert cache["b"] == 1
    cache.set("c", 2, ttl=0.002)
    time.sleep(0.01)
    cache.set("d", 3, ttl=60)
    assert "c" not in cache and "b" in cache
    assert len(cache) == 2 and cache.stats().evictions == 0


def test_loader_can_reenter_and_propagates_failure() -> None:
    cache = MemoryLruCache[str, bytes](6)

    def load() -> bytes:
        cache["other"] = b"!"
        return b"hello"

    def fail() -> bytes:
        raise LookupError("loader")

    assert cache.get_or_set("a", load) == b"hello"
    assert cache.get_or_set("a", fail) == b"hello"
    assert cache.stats().weight == 6
    assert cache.delete("a") and not cache.delete("a")
    with pytest.raises(LookupError, match="loader"):
        cache.get_or_set("a", fail)
    assert "a" not in cache and cache["other"] == b"!"


def test_hash_collisions_and_fallible_python_equality() -> None:
    cache = MemoryLruCache[object, int](2)

    class Key:
        def __hash__(self) -> int:
            return 1

        def __eq__(self, other: object) -> bool:
            if isinstance(other, Key):
                return len(cache) > 0
            raise LookupError("equality")

    cache[Key()] = 7
    assert cache[Key()] == 7
    with pytest.raises(LookupError, match="equality"):
        cache[1] = 5
    with pytest.raises(TypeError):
        _ = cache[[]]
    assert cache[Key()] == 7


def test_cache_releases_cyclic_python_objects() -> None:
    class Value:
        def __init__(self) -> None:
            self.cache = MemoryLruCache[object, object](1, ttl=60)
            self.cache[self] = self

    value = Value()
    ref = weakref.ref(value)
    del value
    gc.collect()
    assert ref() is None


def test_cached_wraps_functions_and_respects_keyword_order_and_none() -> None:
    cache = MemoryLruCache[object, int | None](3)
    calls: list[int] = []

    @cached(cache)
    def first(a: int, b: int) -> int | None:
        calls.append(a + b)
        return None

    @cached(cache)
    def second(a: int, b: int) -> int:
        return a * b

    assert first(a=1, b=2) is first(b=2, a=1) is None
    assert calls == [3] and second(a=1, b=2) == 2
    assert first.__name__ == "first"


def test_cached_custom_key_cost_and_ttl() -> None:
    cache = MemoryLruCache[int, str](3, ttl=0)

    @cached(cache, key=len, cost=len, ttl=60)
    def join(items: list[str]) -> str:
        return "".join(items)

    assert join(["ab"]) == "ab"
    assert join(["same key"]) == "ab"
    assert cache.stats().weight == 2
    assert join(["ab", "cd"]) == "abcd" and 2 not in cache


def test_cached_needs_only_get_and_set() -> None:
    class Backend(dict[int, str]):
        def set(
            self, key: int, value: str, /, *, cost: int | None = None, ttl: float | None = None
        ) -> None:
            assert key not in self and cost == 2 and ttl == 5
            self[key] = value

    backend: Cache[int, str] = Backend()

    @cached(backend, key=int, cost=2, ttl=5)
    def render(value: int) -> str:
        return str(value)

    assert render(42) == render(42) == "42"
