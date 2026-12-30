"""Exercise the shared core v1 corpus through the installed wheel."""

import json
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Timer
from typing import TypedDict

import covalence
import pytest
from covalence import Cid
from covalence.wasm import Budget, CompiledModule, Limits, WasmError, WasmRuntime

from .test_telemetry import Spans

VECTORS = Path(__file__).resolve().parents[2] / "lib/wasm/tests/vectors"


class Vector(TypedDict, total=False):
    name: str
    module: str
    input: str
    output: str
    error: str
    requires: str
    action: str
    other: str
    trace: str
    repeat: int
    parallel: int
    then: "Vector"
    module_bytes: int
    memory_bytes: int
    table_elements: int
    input_bytes: int
    output_bytes: int
    fuel: int
    cpu_ms: int
    deadline_ms: int
    cancel_ms: int


def compile_vector(v: Vector, source: bytes) -> CompiledModule:
    limits = Limits(
        module_bytes=v.get("module_bytes", 8 << 20),
        memory_bytes=v.get("memory_bytes", 64 << 20),
        table_elements=v.get("table_elements", 65536),
        input_bytes=v.get("input_bytes", 1 << 20),
        output_bytes=v.get("output_bytes", 1 << 20),
    )
    runtime = WasmRuntime(limits)
    module = runtime.compile(source)
    if "action" not in v:
        return module
    if v["action"] == "hit":
        module = runtime.compile(source, expected=Cid.of(source))
        assert runtime.cache_stats().hits == 1
        return module
    other = (VECTORS / v["other"]).read_bytes()
    if v["action"] == "mismatch":
        try:
            return runtime.compile(other, expected=Cid.of(source))
        finally:
            assert runtime.cache_stats().hits == 0
    assert v["action"] == "evict"
    first = runtime.cache_stats().weight
    runtime.compile(other)
    second = runtime.cache_stats().weight - first
    small = WasmRuntime(limits, cache_bytes=max(first, second))
    live = small.compile(source)
    small.compile(other)
    assert small.cache_stats().evictions == 1
    small.compile(source)
    assert small.cache_stats().misses == 3
    return live


def invoke(module: CompiledModule, v: Vector) -> None:
    data = bytes.fromhex(v.get("input", ""))
    budget = Budget(
        fuel=v.get("fuel", 10_000_000_000),
        cpu_ms=v.get("cpu_ms"),
        deadline_ms=v.get("deadline_ms"),
    )
    timer = None
    if "cancel_ms" in v:
        if v["cancel_ms"]:
            timer = Timer(v["cancel_ms"] / 1000, budget.cancel)
            timer.start()
        else:
            budget.cancel()
    try:
        if "parallel" in v:
            with ThreadPoolExecutor(v["parallel"]) as pool:
                calls = [pool.submit(module.run, data, budget) for _ in range(v["parallel"])]
                for call in calls:
                    assert call.result().hex() == v["output"]
        else:
            for _ in range(v.get("repeat", 1)):
                assert module.run(data, budget).hex() == v["output"]
    finally:
        if timer is not None:
            timer.join()


@pytest.mark.parametrize(
    "v",
    [json.loads(line) for line in (VECTORS / "core-v1.jsonl").read_text().splitlines()],
    ids=lambda v: v["name"],
)
def test_core_v1(v: Vector) -> None:
    source = (VECTORS / v["module"]).read_bytes()
    if v.get("requires") == "native_artifacts":
        pytest.skip("Only trusted Rust callers can load native artifacts")
    spans = None
    if "trace" in v:
        spans = Spans()
        covalence.instrument_telemetry(tracer=spans.tracer)
    module = None
    try:
        try:
            module = compile_vector(v, source)
            invoke(module, v)
        except WasmError as exc:
            assert isinstance(exc, covalence.Error)
            assert exc.kind == v["error"]
            assert str(exc) == exc.kind
        else:
            assert "error" not in v
        if "then" in v:
            assert module is not None
            invoke(module, v["then"])
    finally:
        if spans is not None:
            covalence.uninstrument_telemetry()
    if spans is not None:
        seen = spans.seen()
        assert [name for name, _ in seen] == ["wasm.compile", "wasm.run"]
        assert seen[0][1]["covalence.outcome"] == "ok"
        assert seen[1][1]["covalence.outcome"] == v["trace"]
        if "error" in v:
            assert seen[1][1]["error.type"] == v["error"]
        assert "secret" not in str(seen) and str(Cid.of(source)) not in str(seen)
