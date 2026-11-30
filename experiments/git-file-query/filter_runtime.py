"""Run the fixed git-file-query/v1 guest; caches are invocation-local."""

from hashlib import sha256
from pathlib import Path

import wasmtime

MAX_PATH = 4096
PREFIX = 64
FUEL = 80_000


def key(path: bytes, prefix: bytes) -> tuple[bytes, bytes]:
    """Use all variable guest inputs. Lengths are implicit in the tuple."""
    if not isinstance(path, bytes) or not isinstance(prefix, bytes):
        raise TypeError("guest inputs must be immutable bytes")
    if len(path) > MAX_PATH or len(prefix) > PREFIX:
        raise ValueError("guest input exceeds the v1 ABI")
    return path, prefix


def reference(path: bytes, prefix: bytes) -> int:
    """Compute the v1 score outside WASM, on the same bounded byte view."""
    return 2 * prefix.count(b"\n") + int(path.rsplit(b"/", 1)[-1].startswith(b"e"))


def compile_guest():
    config = wasmtime.Config()
    config.consume_fuel = True
    engine = wasmtime.Engine(config)
    wasm = wasmtime.wat2wasm(Path(__file__).with_name("filter.wat").read_text())
    return engine, wasmtime.Module(engine, wasm), sha256(wasm).hexdigest()


def evaluator(compiled, fuel: int = FUEL):
    """Create a fresh guest and instruction budget on each call."""
    engine, module, _ = compiled

    def run(path: bytes, prefix: bytes) -> int:
        path, prefix = key(path, prefix)
        with wasmtime.Store(engine) as store:
            store.set_limits(memory_size=65536, instances=1, memories=1)
            store.set_fuel(fuel)
            exports = wasmtime.Instance(store, module, []).exports(store)
            exports["memory"].write(store, path, 0)
            exports["memory"].write(store, prefix, MAX_PATH)
            return exports["score"](store, len(path), len(prefix))

    return run


def cached(run):
    """Make a cache for one frozen evaluator (module, ABI, engine and fuel)."""
    entries = {}

    def evaluate(path: bytes, prefix: bytes) -> tuple[int, bool]:
        inputs = key(path, prefix)
        if inputs in entries:
            return entries[inputs], True
        result = run(*inputs)  # A trap never populates an entry.
        entries[inputs] = result
        return result, False

    return evaluate
