"""`instrument_telemetry` records each call once, under its caller, without content."""

import asyncio
import json
import os
import signal
import subprocess
import sys
from collections.abc import Callable, Iterator, Sequence
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, HTTPServer
from io import BytesIO
from pathlib import Path
from threading import Thread

import covalence
import pytest
from covalence import Cas, Cid, IntegrityError, Kv, SchemaError, Value
from covalence.cas import AsyncCas, CachedCas, VerifiedCas, WriteBatch, get_typed, put_typed
from covalence.files import ChunkedFile
from covalence.sandbox import (
    Gateway,
    Gpu,
    Policy,
    SandboxRefusedError,
    SandboxSpec,
    SandboxUnavailableError,
    UnsupportedOptionsError,
)
from covalence.tasks import TaskRoot
from opentelemetry import trace
from opentelemetry.sdk.trace import ReadableSpan, TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.sdk.trace.sampling import ALWAYS_OFF

OK: dict[str, object] = {"covalence.provider": "cas", "covalence.outcome": "ok"}
MISS: dict[str, object] = {**OK, "covalence.hit": False}


class Spans:
    """An in-memory tracer and what it has recorded."""

    def __init__(self) -> None:
        self.exporter = InMemorySpanExporter()
        self.provider = TracerProvider()
        self.provider.add_span_processor(SimpleSpanProcessor(self.exporter))
        self.tracer = self.provider.get_tracer("test")

    def take(self) -> Sequence[ReadableSpan]:
        spans = self.exporter.get_finished_spans()
        self.exporter.clear()
        return spans

    def seen(self) -> list[tuple[str, dict[str, object]]]:
        return [(span.name, dict(span.attributes or {})) for span in self.take()]


@pytest.fixture
def spans() -> Iterator[Spans]:
    """Record spans for one test. Turning them on twice must not duplicate any."""
    spans = Spans()
    covalence.instrument_telemetry(tracer=spans.tracer)
    covalence.instrument_telemetry(tracer=spans.tracer)
    yield spans
    covalence.uninstrument_telemetry()


def caller(span: ReadableSpan) -> int | None:
    """The ID of a span's parent, or None for a root."""
    return None if span.parent is None else span.parent.span_id


def own_id(span: ReadableSpan) -> int:
    context = span.get_span_context()
    assert context is not None
    return context.span_id


def hit(size: int) -> dict[str, object]:
    return {**OK, "covalence.hit": True, "covalence.bytes": size}


def test_each_store_call_is_one_span_without_content(spans: Spans, tmp_path: Path) -> None:
    data, name = b"private-block", tmp_path / "private"
    size = len(data)
    name.write_bytes(data)
    cas, absent = Cas.memory(), Cid.of(b"absent")
    key = cas.put(data)
    root = cas.put_map([(b"private-key", Value(1))])
    spans.take()

    wrote = {**OK, "covalence.bytes": size}
    calls: list[tuple[str, Callable[[], object], dict[str, object]]] = [
        ("put", lambda: cas.put(data), wrote),
        ("put_file", lambda: cas.put_file(name), wrote),
        ("put_from", lambda: cas.put_from(key, [data], size), wrote),
        ("put_fileobj", lambda: cas.put_fileobj(BytesIO(data), max_bytes=99), OK),
        ("put_value", lambda: cas.put_value("abc"), {**OK, "covalence.bytes": 4}),
        ("put_map", lambda: cas.put_map([]), OK),
        ("get", lambda: cas.get(key), hit(size)),
        ("get", lambda: cas.get(absent), MISS),
        ("get_fact", lambda: cas.get_fact(key), hit(size)),
        ("get_file", lambda: cas.get_file(key, name), hit(size)),
        ("get_to", lambda: cas.get_to(key, BytesIO(), max_bytes=99), hit(size)),
        ("get_to", lambda: cas.get_to(absent, BytesIO(), max_bytes=99), MISS),
        ("get_range", lambda: cas.get_range(key, 1, 3), hit(3)),
        ("get_range_unchecked", lambda: cas.get_range_unchecked(key, 1, 3), hit(3)),
        ("size", lambda: cas.size(key), hit(size)),
        ("size_unchecked", lambda: cas.size_unchecked(absent), MISS),
        ("has", lambda: cas.has(key), {**OK, "covalence.hit": True}),
        ("has", lambda: cas.has(absent), MISS),
        ("missing", lambda: cas.missing([key, absent]), {**OK, "covalence.batch.count": 2}),
        ("map_get", lambda: cas.map_get(root, b"private-key"), {**OK, "covalence.hit": True}),
        ("map_get", lambda: cas.map_get(root, b"other"), MISS),
        ("erase", lambda: cas.erase([key, absent]), {**OK, "covalence.batch.count": 2}),
    ]
    for method, call, attributes in calls:
        call()
        (span,) = spans.take()
        assert (span.name, dict(span.attributes or {})) == (f"cas.{method}", attributes)
        assert span.status.status_code is trace.StatusCode.UNSET
        text = span.to_json()
        assert "private" not in text and str(key) not in text and str(root) not in text


def test_batches_count_repeats_and_empty_blocks(spans: Spans) -> None:
    store = Cas.memory()
    a, b = store.put_many([b"", b"1234567"])
    cached = CachedCas(Cas.memory(), store)
    wanted = [a, b, Cid.of(b"absent"), b]
    assert cached.get_many(wanted, max_bytes=14) == [b"", b"1234567", None, b"1234567"]
    with pytest.raises(OverflowError):
        VerifiedCas(store).get_many([a, b], max_bytes=1)
    batch = WriteBatch(store, max_bytes=1000)
    batch.store.put(b"buffered")
    assert batch.flush() == 1
    assert spans.seen() == [
        ("cas.put_many", {**OK, "covalence.batch.count": 2, "covalence.bytes": 7}),
        (
            "cas.get_many",
            {
                "covalence.provider": "cachedcas",
                "covalence.outcome": "ok",
                "covalence.batch.count": 4,
                "covalence.batch.hits": 3,
                "covalence.batch.misses": 1,
                "covalence.bytes": 14,
            },
        ),
        (
            "cas.get_many",
            {
                "covalence.provider": "verifiedcas",
                "covalence.outcome": "error",
                "covalence.batch.count": 2,
                "error.type": "OverflowError",
            },
        ),
        ("cas.put", {**OK, "covalence.bytes": 8}),
        (
            "cas.flush",
            {
                "covalence.provider": "writebatch",
                "covalence.outcome": "ok",
                "covalence.batch.count": 1,
            },
        ),
    ]


def test_failures_have_a_type_but_no_message(spans: Spans) -> None:
    class Corrupt:
        def put(self, data: bytes) -> Cid:
            return Cid.of(data)

        def get(self, cid: Cid) -> bytes | None:
            return b"private"

    with pytest.raises(IntegrityError):
        VerifiedCas(Corrupt()).get(Cid.of(b"x"))
    # Refused before the call starts, so nothing ran and nothing was cancelled.
    with pytest.raises(ValueError):
        Cas.memory().get_many([Cid.of(b"x", "sha512")], max_bytes=1)
    (span,) = spans.take()
    assert span.attributes is not None
    assert span.attributes["error.type"] == "IntegrityError"
    assert span.attributes["covalence.outcome"] == "error"
    assert span.status.status_code is trace.StatusCode.ERROR
    assert span.status.description is None
    assert not span.events


def test_typed_records_include_the_calls_of_a_python_client(spans: Spans) -> None:
    class Client:
        store = Cas.memory()

        def put(self, data: bytes) -> Cid:
            return self.store.put(data)

        def get(self, cid: Cid) -> bytes | None:
            return self.store.get(cid)

    client = Client()
    root = TaskRoot(Cid.of(b"spec", codec="drisl"))
    with spans.tracer.start_as_current_span("request") as request:
        key = put_typed(client, root)
        assert get_typed(client, key, TaskRoot) == root
        assert get_typed(client, Cid.of(b"absent", codec="drisl"), TaskRoot) is None
        assert trace.get_current_span() is request
    inner_put, put, inner_get, get, _, miss, _ = spans.take()
    assert [span.name for span in (inner_put, put, inner_get, get, miss)] == [
        "cas.put",
        "cas.put_typed",
        "cas.get",
        "cas.get_typed",
        "cas.get_typed",
    ]
    for outer, inner in ((put, inner_put), (get, inner_get)):
        assert outer.parent == request.get_span_context()
        assert inner.parent == outer.get_span_context()
        assert outer.attributes is not None
        assert outer.attributes["covalence.provider"] == "client"
    assert miss.attributes is not None
    assert miss.attributes["covalence.hit"] is False

    # Without a Python client in between, the store's own reads have no span.
    other = client.store.put_value({"other": 1})
    spans.take()
    with pytest.raises(SchemaError):
        get_typed(client.store, other, ChunkedFile)
    assert spans.seen() == [("cas.get_typed", {**OK, "covalence.hit": True})]


def test_concurrent_reads_stay_under_their_own_caller(spans: Spans) -> None:
    store = Cas.memory()
    keys = [store.put(bytes([n])) for n in range(8)]
    cas = AsyncCas(store, max_concurrency=4)
    spans.take()

    async def request(key: Cid) -> None:
        with spans.tracer.start_as_current_span(str(key)):
            await cas.get(key)
            await asyncio.gather(cas.get_many([key], max_bytes=9), cas.run(store.has, key))

    async def serve() -> None:
        await asyncio.gather(*map(request, keys))

    def work(key: Cid) -> None:
        with spans.tracer.start_as_current_span(str(key)):
            store.get(key)

    asyncio.run(serve())
    done = spans.take()
    roots = {own_id(span): span.name for span in done if caller(span) is None}
    assert sorted(roots.values()) == sorted(map(str, keys))
    children = [(roots[id], span.name) for span in done if (id := caller(span))]
    names = ["cas.get", "cas.get_many", "cas.has"]
    assert sorted(children) == sorted((str(key), name) for key in keys for name in names)

    with ThreadPoolExecutor(8) as threads:
        list(threads.map(work, keys * 20))
    done = spans.take()
    ids = {own_id(span) for span in done if caller(span) is None}
    parents = [id for span in done if (id := caller(span))]
    assert len(parents) == len(ids) == 160
    assert set(parents) == ids


@pytest.mark.parametrize(
    ("error", "attributes"),
    [
        (asyncio.CancelledError(), {"covalence.outcome": "cancelled"}),
        (RuntimeError("private"), {"covalence.outcome": "error", "error.type": "RuntimeError"}),
    ],
)
def test_a_callback_can_cancel_or_fail_a_call(
    spans: Spans, error: BaseException, attributes: dict[str, object]
) -> None:
    class Writer:
        def write(self, data: bytes) -> int:
            raise error

    cas = Cas.memory()
    key = cas.put(b"x")
    spans.take()
    with pytest.raises(type(error)) as raised:
        cas.get_to(key, Writer(), max_bytes=1)
    assert raised.value is error
    (span,) = spans.take()
    assert dict(span.attributes or {}) == {"covalence.provider": "cas", **attributes}
    failed = span.status.status_code is trace.StatusCode.ERROR
    assert failed == ("error.type" in attributes)
    assert "private" not in span.to_json()


def test_an_abandoned_async_read_keeps_its_own_outcome(spans: Spans) -> None:
    async def scenario() -> None:
        started, go = asyncio.Event(), asyncio.Event()
        loop = asyncio.get_running_loop()

        class Slow:
            def put(self, data: bytes) -> Cid:
                return Cid.of(data)

            def get(self, cid: Cid) -> bytes | None:
                loop.call_soon_threadsafe(started.set)
                asyncio.run_coroutine_threadsafe(go.wait(), loop).result(30)
                return None

        cas = AsyncCas(Slow())
        with spans.tracer.start_as_current_span("request"):
            read = asyncio.create_task(cas.get(Cid.of(b"x")))
            await started.wait()
            read.cancel()
            with pytest.raises(asyncio.CancelledError):
                await read
        assert [span.name for span in spans.exporter.get_finished_spans()] == ["request"]
        go.set()
        async with asyncio.timeout(30):
            while len(spans.exporter.get_finished_spans()) < 2:
                await asyncio.sleep(0.001)

    asyncio.run(scenario())
    request, read = spans.take()
    assert read.parent == request.get_span_context()
    assert read.attributes is not None
    assert read.attributes["covalence.outcome"] == "ok"


class Service(BaseHTTPRequestHandler):
    """A gateway that finds every sandbox running, and stops none."""

    interrupt = False

    def do_POST(self) -> None:
        name = json.loads(self.rfile.read(int(self.headers["content-length"])))["name"]
        body = json.dumps({"name": name, "state": "running"}).encode()
        if type(self).interrupt:
            os.kill(os.getpid(), signal.SIGINT)
        self.send_response(500 if self.path.endswith("stop") else 200)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:
        pass


@pytest.fixture
def gateway() -> Iterator[Gateway]:
    with HTTPServer(("127.0.0.1", 0), Service) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        yield Gateway(f"http://127.0.0.1:{server.server_port}", "private-token")
        server.shutdown()
        thread.join()


def test_sandbox_calls_say_what_was_asked_and_how_it_went(gateway: Gateway, spans: Spans) -> None:
    policy = Policy(cpu_millis=1500, memory_mib=2048, internet=True, gpu=Gpu("H100", 2))
    image = "registry.test/image:tag"
    spec = SandboxSpec(
        image,
        ["private-command"],
        policy=policy,
        lifetime_seconds=60,
        env={"KEY": "private-env"},
    )
    unbounded = SandboxSpec(
        "https://user:private@registry.test/image", ["x"], policy=policy, lifetime_seconds=None
    )
    with spans.tracer.start_as_current_span("request") as request:
        assert gateway.launch("ar-1", spec).health == "up"
        with pytest.raises(UnsupportedOptionsError):
            gateway.launch("ar-1", unbounded)
        assert gateway.status("ar-1").health == "up"
        with pytest.raises(SandboxUnavailableError):
            gateway.stop("ar-1")
        for call in (gateway.suspend, gateway.resume):
            with pytest.raises(SandboxRefusedError):
                call("ar-1")
        assert trace.get_current_span() is request
    done = spans.take()
    named = {"covalence.provider": "gateway", "covalence.sandbox.id": "ar-1"}
    resources = {
        "covalence.resources.cpu": 1.5,
        "covalence.resources.memory": 2048,
        "covalence.resources.gpu": 2,
        "covalence.resources.gpu_model": "H100",
    }
    up = {"covalence.sandbox.health": "up", "covalence.outcome": "ok"}

    def failed(error: str) -> dict[str, object]:
        return {**named, "covalence.outcome": "error", "error.type": error}

    assert [(span.name, dict(span.attributes or {})) for span in done[:-1]] == [
        ("sandbox.launch", {**named, **resources, **up, "covalence.image": image}),
        ("sandbox.launch", {**failed("UnsupportedOptionsError"), **resources}),
        ("sandbox.status", {**named, **up}),
        ("sandbox.stop", failed("SandboxUnavailableError")),
        ("sandbox.suspend", failed("SandboxRefusedError")),
        ("sandbox.resume", failed("SandboxRefusedError")),
    ]
    for span in done[:-1]:
        assert span.parent == request.get_span_context()
        assert "private" not in span.to_json()


@pytest.mark.skipif(os.name != "posix", reason="needs POSIX signals")
def test_an_interrupt_reaches_the_caller_and_not_the_tracer(
    gateway: Gateway, spans: Spans, monkeypatch: pytest.MonkeyPatch
) -> None:
    # The signal arrives during the native call. Python would first see it in
    # the tracer's code.
    monkeypatch.setattr(Service, "interrupt", True)
    with pytest.raises(KeyboardInterrupt):
        gateway.status("ar-1")
    assert [name for name, _ in spans.seen()] == ["sandbox.status"]
    assert not trace.get_current_span().is_recording()
    monkeypatch.setattr(Service, "interrupt", False)
    assert gateway.status("ar-1").health == "up"


def test_other_libraries_in_the_extension_stay_silent(s3_cas: Cas, spans: Spans) -> None:
    key = s3_cas.put(b"block")
    assert s3_cas.get(key) == b"block"
    assert [name for name, _ in spans.seen()] == ["cas.put", "cas.get"]


def test_it_turns_off_and_moves_to_another_tracer(spans: Spans) -> None:
    cas, other = Cas.memory(), Spans()

    class Client:
        def put(self, data: bytes) -> Cid:
            covalence.uninstrument_telemetry()
            return cas.put(data)

        def get(self, cid: Cid) -> bytes | None:
            return None

    # A span that is open when recording stops still ends.
    VerifiedCas(Client()).put(b"x")
    assert [name for name, _ in spans.seen()] == ["cas.put"]
    cas.put(b"x")
    covalence.uninstrument_telemetry()
    covalence.instrument_telemetry(tracer=other.tracer)
    cas.put(b"x")
    assert not spans.take()
    assert len(other.take()) == 1


def test_unsampled_calls_still_carry_their_context(spans: Spans) -> None:
    tracer = TracerProvider(sampler=ALWAYS_OFF).get_tracer("test")
    covalence.instrument_telemetry(tracer=tracer)
    seen: list[trace.SpanContext] = []

    class Writer(BytesIO):
        def write(self, data: object, /) -> int:
            seen.append(trace.get_current_span().get_span_context())
            return 1

    cas = Cas.memory()
    with tracer.start_as_current_span("request") as request:
        cas.get_to(cas.put(b"x"), Writer(), max_bytes=1)
    assert seen[0].trace_id == request.get_span_context().trace_id
    assert seen[0].span_id != request.get_span_context().span_id


def test_a_broken_tracer_is_reported_and_never_fails_a_call(
    spans: Spans, monkeypatch: pytest.MonkeyPatch
) -> None:
    class Broken:
        calls = 0

        def start_span(self, name: str, **options: object) -> trace.Span:
            self.calls += 1
            raise LookupError("tracer")

    reported: list[object] = []
    monkeypatch.setattr(sys, "unraisablehook", lambda event: reported.append(event.exc_type))
    tracer, cas = Broken(), Cas.memory()
    covalence.instrument_telemetry(tracer=tracer)
    assert cas.get(cas.put(b"x")) == b"x"
    assert reported == [LookupError, LookupError]
    covalence.uninstrument_telemetry()
    cas.put(b"x")
    assert tracer.calls == 2
    with pytest.raises(AttributeError):
        covalence.instrument_telemetry(tracer=object())


def test_the_global_provider_can_be_set_later() -> None:
    script = """
import covalence
from opentelemetry import trace
from tests.test_telemetry import Spans

covalence.instrument_telemetry()
cas = covalence.Cas.memory()
cas.put(b"before")
spans = Spans()
trace.set_tracer_provider(spans.provider)
cas.put(b"after")
(span,) = spans.take()
assert span.instrumentation_scope.name == "covalence"
assert span.instrumentation_scope.version == covalence.__version__
"""
    run_python(script)


def test_opentelemetry_is_optional() -> None:
    script = """
import sys

sys.modules["opentelemetry"] = None
import covalence

cas = covalence.Cas.memory()
try:
    covalence.instrument_telemetry()
except ImportError:
    pass
else:
    raise AssertionError
covalence.uninstrument_telemetry()
assert cas.get(cas.put(b"x")) == b"x"
"""
    run_python(script)


def run_python(script: str) -> None:
    root = str(Path(__file__).resolve().parent.parent)
    # Isolated mode keeps the source tree's `covalence` out, except for `tests`.
    setup = f"import sys; sys.path.append({root!r})\n"
    result = subprocess.run(
        [sys.executable, "-I", "-c", setup + script], capture_output=True, text=True
    )
    assert result.returncode == 0, result.stderr


def test_kv_stores_are_traced_like_any_other(spans: Spans) -> None:
    cas = Cas.kv(Kv.memory(), compression="zstd")
    cas.get(cas.put(b"x" * 100))
    assert spans.seen() == [("cas.put", {**OK, "covalence.bytes": 100}), ("cas.get", hit(100))]
