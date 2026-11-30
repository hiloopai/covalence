"""Run-owned stores and loopback servers for installed-wheel tests."""

import os
import threading
from collections.abc import Callable, Iterator
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

import pytest
from covalence import Cas, Kv

from .http_helpers import FakeS3, RangedS3


@pytest.fixture(params=["memory", "sqlite", "sqlite-file", "kv-memory"])
def local_cas_factory(
    request: pytest.FixtureRequest, tmp_path_factory: pytest.TempPathFactory
) -> Callable[[], Cas]:
    """Construct a fresh selected store for each independently ingested case."""

    def create() -> Cas:
        if request.param == "memory":
            return Cas.memory()
        if request.param == "sqlite":
            return Cas.sqlite()
        if request.param == "sqlite-file":
            return Cas.sqlite(tmp_path_factory.mktemp("sqlite") / "cas.sqlite")
        return Cas.kv(Kv.memory())

    return create


@pytest.fixture
def http_server() -> (
    Iterator[Callable[[type[BaseHTTPRequestHandler]], ThreadingHTTPServer]]
):
    """Close each server and join its serving thread even after a test fails."""
    with ExitStack() as stack:

        def create(handler: type[BaseHTTPRequestHandler]) -> ThreadingHTTPServer:
            server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
            stack.callback(server.server_close)
            server.objects, server.requests, server.denied = {}, [], set()
            server.lock = threading.Lock()
            server.live, server.peak, server.delay = 0, 0, 0
            server.failure = None
            server.headers = []
            server.pending_headers, server.peak_before_headers = 0, 0
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            stack.callback(thread.join)
            stack.callback(server.shutdown)
            return server

        yield create


@pytest.fixture
def isolated_aws(tmp_path: Path) -> Iterator[None]:
    # Match the original clear=True boundary, including restoration of raw
    # os.environ updates in credential tests and native getenv() lookups.
    with mock.patch.dict(
        os.environ,
        {"HOME": str(tmp_path), "AWS_EC2_METADATA_DISABLED": "true"},
        clear=True,
    ):
        yield


@pytest.fixture
def s3_server(http_server, isolated_aws: None, monkeypatch: pytest.MonkeyPatch):
    server = http_server(FakeS3)
    monkeypatch.setenv(
        "AWS_ENDPOINT_URL", f"http://127.0.0.1:{server.server_address[1]}"
    )
    return server


@pytest.fixture
def ranged_s3(http_server, isolated_aws: None, monkeypatch: pytest.MonkeyPatch):
    server = http_server(RangedS3)
    server.delay = 0.01
    monkeypatch.setenv(
        "AWS_ENDPOINT_URL", f"http://127.0.0.1:{server.server_address[1]}"
    )
    monkeypatch.setenv("AWS_ACCESS_KEY_ID", "test-key")
    monkeypatch.setenv("AWS_SECRET_ACCESS_KEY", "test-secret")
    return server


@pytest.fixture
def s3_cas(ranged_s3) -> Cas:
    return Cas.kv(Kv.s3("s3://bucket/p", region="us-east-1", concurrency=1))
