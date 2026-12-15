"""Synchronous caches and a decorator for memoizing Python calls."""

import functools
import typing
from collections import abc

from ._native import CacheStats, MemoryLruCache, NoopCache

__all__ = ["Cache", "CacheStats", "MemoryLruCache", "NoopCache", "cached"]

_K = typing.TypeVar("_K")
_K_contra = typing.TypeVar("_K_contra", contravariant=True)
_V = typing.TypeVar("_V")
_D = typing.TypeVar("_D")
_P = typing.ParamSpec("_P")


@typing.runtime_checkable
class Cache(typing.Protocol[_K_contra, _V]):
    """A key-value cache that may discard entries at any time."""

    @typing.overload
    def get(self, key: _K_contra, default: None = None, /) -> _V | None: ...

    @typing.overload
    def get(self, key: _K_contra, default: _V, /) -> _V: ...

    @typing.overload
    def get(self, key: _K_contra, default: _D, /) -> _V | _D: ...

    def get(self, key: _K_contra, default: object = None, /) -> object:
        """Return the value for key, or default on a miss."""
        ...

    def set(
        self, key: _K_contra, value: _V, /, *, cost: int | None = None, ttl: float | None = None
    ) -> None:
        """Replace an entry with optional cost and lifetime in seconds."""
        ...


def cached(
    cache: Cache[_K, _V],
    *,
    key: abc.Callable[..., _K] | None = None,
    cost: int | abc.Callable[[_V], int] | None = None,
    ttl: float | None = None,
) -> abc.Callable[[abc.Callable[_P, _V]], abc.Callable[_P, _V]]:
    """Memoize a synchronous function in the supplied cache.

    The default key includes the function, positional arguments and sorted
    keyword arguments. Provide key(*args, **kwargs) for unhashable inputs or
    to share entries between functions. Cost can be an integer or a function
    of the result. Racing misses may run the function more than once.
    """
    missing = object()

    def decorate(fn: abc.Callable[_P, _V]) -> abc.Callable[_P, _V]:
        @functools.wraps(fn)
        def wrapped(*args: _P.args, **kwargs: _P.kwargs) -> _V:
            k = (
                typing.cast(_K, (fn, args, tuple(sorted(kwargs.items()))))
                if key is None
                else key(*args, **kwargs)
            )
            hit = cache.get(k, missing)
            if hit is not missing:
                return typing.cast(_V, hit)
            result = fn(*args, **kwargs)
            cache.set(k, result, cost=cost(result) if callable(cost) else cost, ttl=ttl)
            return result

        return wrapped

    return decorate
